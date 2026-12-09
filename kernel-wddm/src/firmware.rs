//! Clean-room runtime GSP firmware file reader (`ZwCreateFile` / `ZwReadFile`).
//! Firmware blobs (`gsp_ga10x.bin`, `gsp_tu10x.bin`) are loaded at runtime from the
//! local Windows DriverStore and are never bundled into this repository.

use crate::nt::{
    ExAllocatePool2, ExFreePoolWithTag, FileStandardInformation, Handle, IoStatusBlock,
    ObjectAttributes, Pvoid, RtlInitUnicodeString, UnicodeString, ZwClose, ZwCreateFile,
    ZwQueryInformationFile, ZwReadFile, FILE_ATTRIBUTE_NORMAL, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
    FILE_SHARE_READ, FILE_STANDARD_INFORMATION_CLASS, FILE_SYNCHRONOUS_IO_NONALERT, GENERIC_READ,
    NVWIN_POOL_TAG, OBJ_CASE_INSENSITIVE, OBJ_KERNEL_HANDLE, POOL_FLAG_NON_PAGED,
};
use nv_win_abi::NtStatus;
use nv_win_core::gpu::chip_arch::ArchFamily;
use nv_win_core::gpu::pre_gsp::gm200_cold_plan::{PROM_BASE, prom_extent};
use nv_win_core::gpu::MmioAccess;
use nv_win_core::gpu::gsp_boot::driver_store_gsp_filename;

/// Maximum single firmware blob read size (128 MiB guard).
const MAX_FIRMWARE_BYTES: usize = 128 * 1024 * 1024;

pub struct FirmwareBuffer {
    ptr: *mut u8,
    len: usize,
}

impl FirmwareBuffer {
    pub fn as_slice(&self) -> &[u8] {
        if self.ptr.is_null() || self.len == 0 {
            &[]
        } else {
            unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
        }
    }
}

impl Drop for FirmwareBuffer {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { ExFreePoolWithTag(self.ptr.cast(), NVWIN_POOL_TAG) };
            self.ptr = core::ptr::null_mut();
            self.len = 0;
        }
    }
}

/// Copy the board's already-readable PROM aperture into bounded owned memory.
/// This never changes ROM shadow controls or touches the contents of DriverStore.
pub fn capture_m40_prom(
    mmio: &impl MmioAccess,
    mapped_bar0_bytes: u64,
) -> Result<FirmwareBuffer, NtStatus> {
    let mapped = mapped_bar0_bytes
        .saturating_sub(u64::from(PROM_BASE))
        .min(u64::from(u32::MAX)) as u32;
    let extent = prom_extent(|offset| mmio.read32(PROM_BASE + offset), mapped)
        .ok_or(NtStatus::NOT_SUPPORTED)?;
    let len = extent as usize;
    let ptr = unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, len, NVWIN_POOL_TAG) }.cast::<u8>();
    if ptr.is_null() {
        return Err(NtStatus::INSUFFICIENT_RESOURCES);
    }
    let buf = FirmwareBuffer { ptr, len };
    let snapshot = unsafe { core::slice::from_raw_parts_mut(ptr, len) };
    for (i, word) in snapshot.chunks_exact_mut(4).enumerate() {
        word.copy_from_slice(&mmio.read32(PROM_BASE + (i as u32) * 4).to_le_bytes());
    }
    Ok(buf)
}

/// Reads an arbitrary DriverStore firmware file identified by NT path (`\SystemRoot\...` or `\??\...`).
pub unsafe fn load_firmware_file(nt_path: &mut UnicodeString) -> Result<FirmwareBuffer, NtStatus> {
    let mut handle: Handle = core::ptr::null_mut();
    let mut iosb = IoStatusBlock::default();
    let mut oa = ObjectAttributes {
        length: core::mem::size_of::<ObjectAttributes>() as u32,
        root_directory: core::ptr::null_mut(),
        object_name: nt_path as *mut UnicodeString,
        attributes: OBJ_CASE_INSENSITIVE | OBJ_KERNEL_HANDLE,
        security_descriptor: core::ptr::null_mut(),
        security_quality_of_service: core::ptr::null_mut(),
    };

    let st = unsafe {
        ZwCreateFile(
            &mut handle,
            GENERIC_READ,
            &mut oa,
            &mut iosb,
            core::ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ,
            FILE_OPEN,
            FILE_SYNCHRONOUS_IO_NONALERT | FILE_NON_DIRECTORY_FILE,
            core::ptr::null_mut(),
            0,
        )
    };
    if st < 0 {
        return Err(NtStatus(st));
    }

    let mut std_info = FileStandardInformation {
        allocation_size: 0,
        end_of_file: 0,
        number_of_links: 0,
        delete_pending: 0,
        directory: 0,
        _pad: [0; 2],
    };
    let qst = unsafe {
        ZwQueryInformationFile(
            handle,
            &mut iosb,
            (&mut std_info as *mut FileStandardInformation).cast::<core::ffi::c_void>(),
            core::mem::size_of::<FileStandardInformation>() as u32,
            FILE_STANDARD_INFORMATION_CLASS,
        )
    };
    if qst < 0 || std_info.end_of_file <= 0 || (std_info.end_of_file as usize) > MAX_FIRMWARE_BYTES
    {
        unsafe { ZwClose(handle) };
        return Err(if qst < 0 {
            NtStatus(qst)
        } else {
            NtStatus::INVALID_PARAMETER
        });
    }

    let total_len = std_info.end_of_file as usize;
    let buf: Pvoid = unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, total_len, NVWIN_POOL_TAG) };
    if buf.is_null() {
        unsafe { ZwClose(handle) };
        return Err(NtStatus::INSUFFICIENT_RESOURCES);
    }

    let offset: i64 = 0;
    let rst = unsafe {
        ZwReadFile(
            handle,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            &mut iosb,
            buf,
            total_len as u32,
            &offset,
            core::ptr::null(),
        )
    };
    unsafe { ZwClose(handle) };
    if rst < 0 {
        unsafe { ExFreePoolWithTag(buf, NVWIN_POOL_TAG) };
        return Err(NtStatus(rst));
    }

    Ok(FirmwareBuffer {
        ptr: buf.cast::<u8>(),
        len: iosb.information.min(total_len),
    })
}

/// Loads the DriverStore GSP firmware image (`gsp_ga10x.bin` or `gsp_tu10x.bin`) for `family`
/// from `\SystemRoot\System32\drivers\<filename>`. Returns `Err(STATUS_NOT_SUPPORTED)` for
/// Pre-GSP GPUs (`Maxwell..Volta`).
#[inline(never)]
pub unsafe fn load_driver_store_gsp(family: ArchFamily) -> Result<FirmwareBuffer, NtStatus> {
    const GA10X_PATH: [u16; 44] = [
        b'\\' as u16,
        b'S' as u16,
        b'y' as u16,
        b's' as u16,
        b't' as u16,
        b'e' as u16,
        b'm' as u16,
        b'R' as u16,
        b'o' as u16,
        b'o' as u16,
        b't' as u16,
        b'\\' as u16,
        b'S' as u16,
        b'y' as u16,
        b's' as u16,
        b't' as u16,
        b'e' as u16,
        b'm' as u16,
        b'3' as u16,
        b'2' as u16,
        b'\\' as u16,
        b'd' as u16,
        b'r' as u16,
        b'i' as u16,
        b'v' as u16,
        b'e' as u16,
        b'r' as u16,
        b's' as u16,
        b'\\' as u16,
        b'g' as u16,
        b's' as u16,
        b'p' as u16,
        b'_' as u16,
        b'g' as u16,
        b'a' as u16,
        b'1' as u16,
        b'0' as u16,
        b'x' as u16,
        b'.' as u16,
        b'b' as u16,
        b'i' as u16,
        b'n' as u16,
        0,
        0,
    ];
    const TU10X_PATH: [u16; 44] = [
        b'\\' as u16,
        b'S' as u16,
        b'y' as u16,
        b's' as u16,
        b't' as u16,
        b'e' as u16,
        b'm' as u16,
        b'R' as u16,
        b'o' as u16,
        b'o' as u16,
        b't' as u16,
        b'\\' as u16,
        b'S' as u16,
        b'y' as u16,
        b's' as u16,
        b't' as u16,
        b'e' as u16,
        b'm' as u16,
        b'3' as u16,
        b'2' as u16,
        b'\\' as u16,
        b'd' as u16,
        b'r' as u16,
        b'i' as u16,
        b'v' as u16,
        b'e' as u16,
        b'r' as u16,
        b's' as u16,
        b'\\' as u16,
        b'g' as u16,
        b's' as u16,
        b'p' as u16,
        b'_' as u16,
        b't' as u16,
        b'u' as u16,
        b'1' as u16,
        b'0' as u16,
        b'x' as u16,
        b'.' as u16,
        b'b' as u16,
        b'i' as u16,
        b'n' as u16,
        0,
        0,
    ];

    let ptr = match driver_store_gsp_filename(family) {
        Some("gsp_ga10x.bin") => GA10X_PATH.as_ptr(),
        Some("gsp_tu10x.bin") => TU10X_PATH.as_ptr(),
        _ => return Err(NtStatus::NOT_SUPPORTED),
    };
    let mut name = UnicodeString::empty();
    unsafe { RtlInitUnicodeString(&mut name, ptr) };
    unsafe { load_firmware_file(&mut name) }
}

/// Loads the staged GB20x ELF32 GSP-FMC container (`\SystemRoot\System32\drivers\fmc_gb202.bin`).
#[inline(never)]
pub unsafe fn load_driver_store_fmc_gb202() -> Result<FirmwareBuffer, NtStatus> {
    const FMC_PATH: [u16; 44] = [
        b'\\' as u16,
        b'S' as u16,
        b'y' as u16,
        b's' as u16,
        b't' as u16,
        b'e' as u16,
        b'm' as u16,
        b'R' as u16,
        b'o' as u16,
        b'o' as u16,
        b't' as u16,
        b'\\' as u16,
        b'S' as u16,
        b'y' as u16,
        b's' as u16,
        b't' as u16,
        b'e' as u16,
        b'm' as u16,
        b'3' as u16,
        b'2' as u16,
        b'\\' as u16,
        b'd' as u16,
        b'r' as u16,
        b'i' as u16,
        b'v' as u16,
        b'e' as u16,
        b'r' as u16,
        b's' as u16,
        b'\\' as u16,
        b'f' as u16,
        b'm' as u16,
        b'c' as u16,
        b'_' as u16,
        b'g' as u16,
        b'b' as u16,
        b'2' as u16,
        b'0' as u16,
        b'2' as u16,
        b'.' as u16,
        b'b' as u16,
        b'i' as u16,
        b'n' as u16,
        0,
        0,
    ];
    let mut name = UnicodeString::empty();
    unsafe { RtlInitUnicodeString(&mut name, FMC_PATH.as_ptr()) };
    unsafe { load_firmware_file(&mut name) }
}

/// Loads the staged GB20x RISC-V bootloader (`\SystemRoot\System32\drivers\bootloader_gb202.bin`).
#[inline(never)]
pub unsafe fn load_driver_store_bootloader_gb202() -> Result<FirmwareBuffer, NtStatus> {
    const BL_PATH: [u16; 52] = [
        b'\\' as u16,
        b'S' as u16,
        b'y' as u16,
        b's' as u16,
        b't' as u16,
        b'e' as u16,
        b'm' as u16,
        b'R' as u16,
        b'o' as u16,
        b'o' as u16,
        b't' as u16,
        b'\\' as u16,
        b'S' as u16,
        b'y' as u16,
        b's' as u16,
        b't' as u16,
        b'e' as u16,
        b'm' as u16,
        b'3' as u16,
        b'2' as u16,
        b'\\' as u16,
        b'd' as u16,
        b'r' as u16,
        b'i' as u16,
        b'v' as u16,
        b'e' as u16,
        b'r' as u16,
        b's' as u16,
        b'\\' as u16,
        b'b' as u16,
        b'o' as u16,
        b'o' as u16,
        b't' as u16,
        b'l' as u16,
        b'o' as u16,
        b'a' as u16,
        b'd' as u16,
        b'e' as u16,
        b'r' as u16,
        b'_' as u16,
        b'g' as u16,
        b'b' as u16,
        b'2' as u16,
        b'0' as u16,
        b'2' as u16,
        b'.' as u16,
        b'b' as u16,
        b'i' as u16,
        b'n' as u16,
        0,
        0,
        0,
    ];
    let mut name = UnicodeString::empty();
    unsafe { RtlInitUnicodeString(&mut name, BL_PATH.as_ptr()) };
    unsafe { load_firmware_file(&mut name) }
}

/// Loads the staged R620 secondary falcon microcode archive (`\SystemRoot\System32\drivers\ucodes_ga10x.bin`).
#[inline(never)]
pub unsafe fn load_driver_store_ucodes_ga10x() -> Result<FirmwareBuffer, NtStatus> {
    const UCODES_PATH: [u16; 48] = [
        b'\\' as u16,
        b'S' as u16,
        b'y' as u16,
        b's' as u16,
        b't' as u16,
        b'e' as u16,
        b'm' as u16,
        b'R' as u16,
        b'o' as u16,
        b'o' as u16,
        b't' as u16,
        b'\\' as u16,
        b'S' as u16,
        b'y' as u16,
        b's' as u16,
        b't' as u16,
        b'e' as u16,
        b'm' as u16,
        b'3' as u16,
        b'2' as u16,
        b'\\' as u16,
        b'd' as u16,
        b'r' as u16,
        b'i' as u16,
        b'v' as u16,
        b'e' as u16,
        b'r' as u16,
        b's' as u16,
        b'\\' as u16,
        b'u' as u16,
        b'c' as u16,
        b'o' as u16,
        b'd' as u16,
        b'e' as u16,
        b's' as u16,
        b'_' as u16,
        b'g' as u16,
        b'a' as u16,
        b'1' as u16,
        b'0' as u16,
        b'x' as u16,
        b'.' as u16,
        b'b' as u16,
        b'i' as u16,
        b'n' as u16,
        0,
        0,
        0,
    ];
    let mut name = UnicodeString::empty();
    unsafe { RtlInitUnicodeString(&mut name, UCODES_PATH.as_ptr()) };
    unsafe { load_firmware_file(&mut name) }
}
