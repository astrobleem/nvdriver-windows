//! PCIe BAR0/BAR1 resource translation and volatile MMIO implementation of `nv_win_core::gpu::MmioAccess`.

pub(crate) mod bus;
pub(crate) mod resources;
use crate::nt::{Handle, KeGetCurrentIrql, MmMapIoSpace, MmUnmapIoSpace, NtStatusRaw, Pvoid};
use nv_win_abi::{wddm::PciResourceBar, NtStatus};
use nv_win_core::gpu::MmioAccess;

/// WDK PHYSICAL_ADDRESS (LARGE_INTEGER), passed by value on x64.
#[repr(C)]
pub union WdkPhysicalAddress {
    pub quad_part: i64,
}
const _: () = {
    assert!(core::mem::size_of::<WdkPhysicalAddress>() == 8);
    assert!(core::mem::align_of::<WdkPhysicalAddress>() == 8);
};
/// dispmprt.h DXGKCB_MAP_MEMORY and DXGKCB_UNMAP_MEMORY. BOOLEAN is u8,
/// ULONG is u32; MEMORY_CACHING_TYPE is the 32-bit C enumeration.
pub(crate) type MapMemory = unsafe extern "system" fn(
    Handle,
    WdkPhysicalAddress,
    u32,
    u8,
    u8,
    i32,
    *mut Pvoid,
) -> NtStatusRaw;
pub(crate) type UnmapMemory = unsafe extern "system" fn(Handle, Pvoid) -> NtStatusRaw;

struct WdkBarOwner {
    handle: Handle,
    unmap: UnmapMemory,
    address: Pvoid,
}

fn callback_status(status: NtStatusRaw) -> NtStatusRaw {
    if status <= 0 {
        status
    } else {
        NtStatus::UNSUCCESSFUL.raw()
    }
}

/// Uncached BAR0 MMIO mapping owned by `WddmAdapterContext`.
pub struct MappedBar0 {
    base: *mut u8,
    size: usize,
    secondary: Pvoid,
    secondary_size: usize,
    wdk: Option<WdkBarOwner>,
}

impl MappedBar0 {
    pub(crate) fn contains32(&self, offset: u32) -> bool {
        !self.base.is_null()
            && (offset as usize)
                .checked_add(4)
                .is_some_and(|end| end <= self.size)
    }
    pub const fn unmapped() -> Self {
        Self {
            base: core::ptr::null_mut(),
            size: 0,
            secondary: core::ptr::null_mut(),
            secondary_size: 0,
            wdk: None,
        }
    }

    /// A second handle to the register mapping, for a firmware call made
    /// by a path that holds only a shared reference to the adapter. Base and
    /// length are read through a raw pointer, so no reference to the
    /// adapter's `MappedBar0` is formed, shared or exclusive. The handle
    /// does not own the mapping (it must not be unmapped) and carries no
    /// second range.
    ///
    /// # Safety
    /// `map` points to a live `MappedBar0` whose `base` and `size` are not
    /// being written: they change only in StartDevice before the adapter
    /// is published and in StopDevice after its users have drained. The
    /// handle is not used after the mapping is released.
    pub(crate) unsafe fn registers(map: *const MappedBar0) -> Self {
        unsafe {
            Self {
                base: (&raw const (*map).base).read(),
                size: (&raw const (*map).size).read(),
                ..Self::unmapped()
            }
        }
    }

    /// # Safety
    /// The caller owns this translated memory range at PASSIVE_LEVEL
    /// until unmap. 1419368B0 uses its entire length noncached.
    pub unsafe fn map(bar: PciResourceBar) -> Option<Self> {
        const NONCACHED: u32 = 0;
        let map_len = valid_length(bar.physical_address, bar.size)?;
        let va = unsafe { MmMapIoSpace(bar.physical_address, map_len, NONCACHED) };
        if va.is_null() {
            return None;
        }
        Some(Self {
            base: va.cast(),
            size: map_len,
            ..Self::unmapped()
        })
    }

    /// Sole WDK callback mapping path, for the exact PCI M40 receipt.
    /// The caller supplies only the same captured decoded BAR0; no caller
    /// address, I/O-space mapping, user mapping, or secondary range.
    /// At PASSIVE_LEVEL under exclusive StartDevice ownership.
    pub(crate) unsafe fn map_wdk(
        &mut self,
        bar: PciResourceBar,
        handle: Handle,
        map: MapMemory,
        unmap: UnmapMemory,
    ) -> NtStatusRaw {
        if !self.base.is_null()
            || !self.secondary.is_null()
            || self.wdk.is_some()
            || handle.is_null()
            || unsafe { KeGetCurrentIrql() } != 0
        {
            return NtStatus::INVALID_PARAMETER.raw();
        }
        let Some(n) = valid_length(bar.physical_address, bar.size) else {
            return NtStatus::INVALID_PARAMETER.raw();
        };
        let Ok(length) = u32::try_from(n) else {
            return NtStatus::INVALID_PARAMETER.raw();
        };
        let Some(last) = bar.physical_address.checked_add(bar.size - 1) else {
            return NtStatus::INVALID_PARAMETER.raw();
        };
        if last > i64::MAX as u64 {
            return NtStatus::INVALID_PARAMETER.raw();
        }
        let mut address: Pvoid = core::ptr::null_mut();
        // WDK: system-space, memory-resource, noncached. Exact successful
        // return is the ownership grant; error outputs are not addresses.
        let st = unsafe {
            map(
                handle,
                WdkPhysicalAddress {
                    quad_part: bar.physical_address as i64,
                },
                length,
                0,
                0,
                0,
                &mut address,
            )
        };
        if st != NtStatus::SUCCESS.raw() {
            return callback_status(st);
        }
        if address.is_null() {
            return NtStatus::UNSUCCESSFUL.raw();
        }
        // Even a malformed successful address is still a mapping we own:
        // preserve the exact callback/address for cleanup, not for register use.
        self.wdk = Some(WdkBarOwner {
            handle,
            unmap,
            address,
        });
        if (address as usize) & 3 != 0 {
            return NtStatus::UNSUCCESSFUL.raw();
        }
        self.base = address.cast();
        self.size = n;
        NtStatus::SUCCESS.raw()
    }

    pub(crate) fn wdk_owned(&self) -> bool {
        self.wdk.is_some()
    }

    /// Complete the WDK pair while the original handle and translated
    /// resources still belong to this adapter. A failed release keeps the
    /// ownership receipt but revokes register access; only a later successful
    /// callback can retire that address. Never fall back to MmUnmapIoSpace.
    pub(crate) unsafe fn release_wdk(
        &mut self,
        handle: Handle,
        unmap: Option<UnmapMemory>,
        resources_active: bool,
    ) -> NtStatusRaw {
        let Some(owner) = self.wdk.as_ref() else {
            return NtStatus::SUCCESS.raw();
        };
        self.base = core::ptr::null_mut();
        self.size = 0;
        if !resources_active
            || handle != owner.handle
            || !matches!(unmap, Some(f) if core::ptr::fn_addr_eq(f, owner.unmap))
            || unsafe { KeGetCurrentIrql() } != 0
        {
            return NtStatus::INVALID_PARAMETER.raw();
        }
        let st = unsafe { (owner.unmap)(owner.handle, owner.address) };
        if st == NtStatus::SUCCESS.raw() {
            self.wdk = None;
        }
        callback_status(st)
    }

    /// # Safety
    /// StartDevice owns both translated memory ranges. A failed second
    /// map leaves the first owned until common StartDevice cleanup.
    pub(crate) unsafe fn map_ranges(
        &mut self,
        first: PciResourceBar,
        second: PciResourceBar,
        limit: u64,
    ) -> bool {
        if !self.base.is_null() || !self.secondary.is_null() || self.wdk_owned() {
            return false;
        }
        let Some(first) = (unsafe { Self::map(first) }) else {
            return false;
        };
        *self = first;
        let length = second.size.min(limit);
        if length == 0 {
            return true;
        }
        let Some(n) = valid_length(second.physical_address, length) else {
            return false;
        };
        const WRITE_COMBINED: u32 = 2;
        let ptr = unsafe { MmMapIoSpace(second.physical_address, n, WRITE_COMBINED) };
        if ptr.is_null() {
            return false;
        }
        self.secondary = ptr;
        self.secondary_size = n;
        true
    }

    /// # Safety
    /// Exclusive owner, after quiescing all users. 141937530 releases
    /// the optional second mapping before the register mapping.
    pub unsafe fn unmap(&mut self) {
        // A callback mapping can only be retired by release_wdk.
        if self.wdk_owned() {
            return;
        }
        if !self.secondary.is_null() {
            unsafe { MmUnmapIoSpace(self.secondary, self.secondary_size) };
            self.secondary = core::ptr::null_mut();
            self.secondary_size = 0;
        }
        if !self.base.is_null() && self.size != 0 {
            unsafe { MmUnmapIoSpace(self.base.cast(), self.size) };
            self.base = core::ptr::null_mut();
            self.size = 0;
        }
    }
}

fn valid_length(base: u64, len: u64) -> Option<usize> {
    base.checked_add(len.checked_sub(1)?)?;
    (base != 0 && len <= isize::MAX as u64).then_some(len as usize)
}

/// The register mapping by value: base and length read through a raw
/// pointer, so no reference to the adapter's `MappedBar0` is formed. For a
/// reader that holds none of the locks under which other paths borrow that
/// field. Valid until the mapping is released; the holder must be counted
/// by a guard that StopDevice drains first.
#[derive(Clone, Copy)]
pub(crate) struct RawBar0 {
    base: *mut u8,
    size: usize,
}

impl RawBar0 {
    /// # Safety
    /// `map` points to a live `MappedBar0` whose `base` and `size` are not
    /// being written: they change only in StartDevice before the adapter
    /// is published and in StopDevice after its users have drained.
    pub(crate) unsafe fn of(map: *const MappedBar0) -> Self {
        unsafe {
            Self {
                base: (&raw const (*map).base).read(),
                size: (&raw const (*map).size).read(),
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        if self.base.is_null() {
            0
        } else {
            self.size
        }
    }

    fn at(&self, offset: u32) -> Option<*mut u32> {
        let off = offset as usize;
        if self.base.is_null() || off.checked_add(4).is_none_or(|end| end > self.size) {
            return None;
        }
        // SAFETY: inside the mapping.
        Some(unsafe { self.base.add(off).cast::<u32>() })
    }
}

impl MmioAccess for RawBar0 {
    fn read32(&self, offset: u32) -> u32 {
        match self.at(offset) {
            // SAFETY: a mapped register word.
            Some(p) => unsafe { core::ptr::read_volatile(p) },
            None => u32::MAX,
        }
    }

    fn write32(&mut self, offset: u32, value: u32) {
        if let Some(p) = self.at(offset) {
            // SAFETY: a mapped register word.
            unsafe { core::ptr::write_volatile(p, value) }
        }
    }
}

impl MmioAccess for MappedBar0 {
    fn read32(&self, offset: u32) -> u32 {
        let off = offset as usize;
        if self.base.is_null() || off.checked_add(4).is_none_or(|end| end > self.size) {
            return u32::MAX;
        }
        unsafe { core::ptr::read_volatile(self.base.add(off).cast::<u32>()) }
    }

    fn write32(&mut self, offset: u32, value: u32) {
        let off = offset as usize;
        if self.base.is_null() || off.checked_add(4).is_none_or(|end| end > self.size) {
            return;
        }
        unsafe { core::ptr::write_volatile(self.base.add(off).cast::<u32>(), value) }
    }
}
