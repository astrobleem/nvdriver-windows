//! PCIe BAR0/BAR1 resource translation and volatile MMIO implementation of `nv_win_core::gpu::MmioAccess`.

use crate::klog;
use crate::nt::{
    CmResourceList, DeviceBusSpecificResetInfo, DeviceObject, DeviceResetInterfaceStandardV2,
    FunctionLevelDeviceResetParameters, IoAllocateIrp, IoFreeIrp, IoStackLocationQueryInterface,
    IofCallDriver, Irp, KEvent, KeInitializeEvent, KeSetEvent, KeWaitForSingleObject,
    MmMapIoSpaceEx, MmUnmapIoSpace, NtStatusRaw, Pvoid, CM_RESOURCE_TYPE_MEMORY,
    CM_RESOURCE_TYPE_MEMORY_LARGE, GUID_DEVICE_RESET_INTERFACE_STANDARD, IRP_MJ_PNP,
    IRP_MN_QUERY_INTERFACE, PAGE_NOCACHE, PAGE_READWRITE, SL_INVOKE_ON_CANCEL, SL_INVOKE_ON_ERROR,
    SL_INVOKE_ON_SUCCESS, STATUS_MORE_PROCESSING_REQUIRED, STATUS_NOT_SUPPORTED_RAW,
    STATUS_PENDING,
};
use nv_win_abi::wddm::PciResourceBar;
use nv_win_core::gpu::MmioAccess;

/// Uncached BAR0 MMIO mapping owned by `WddmAdapterContext`.
pub struct MappedBar0 {
    base: *mut u8,
    size: usize,
}

impl MappedBar0 {
    pub const fn unmapped() -> Self {
        Self {
            base: core::ptr::null_mut(),
            size: 0,
        }
    }

    /// Maps a PCI memory BAR uncached via `MmMapIoSpaceEx`.
    /// Live RTX 5090 (`GB202`, `621.01` `[O]`) exposes a 64 MiB (`0x0400_0000`) BAR0 register space.
    pub unsafe fn map(bar: PciResourceBar) -> Option<Self> {
        let map_len = (bar.size as usize).min(0x0400_0000);
        if map_len < 0x1000 || bar.physical_address == 0 {
            return None;
        }
        let va: Pvoid =
            unsafe { MmMapIoSpaceEx(bar.physical_address, map_len, PAGE_READWRITE | PAGE_NOCACHE) };
        if va.is_null() {
            return None;
        }
        Some(Self {
            base: va.cast::<u8>(),
            size: map_len,
        })
    }

    pub const fn mapped_bytes(&self) -> usize {
        self.size
    }

    pub unsafe fn unmap(&mut self) {
        if !self.base.is_null() && self.size != 0 {
            unsafe { MmUnmapIoSpace(self.base.cast(), self.size) };
            self.base = core::ptr::null_mut();
            self.size = 0;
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

/// Extracts the first three PCI memory BARs (BAR0 MMIO registers, BAR1 framebuffer aperture,
/// BAR2/BAR3 instance memory aperture) from a Windows PnP `CM_RESOURCE_LIST`.
pub unsafe fn extract_all_bars_from_cm_resource_list(
    list: *const CmResourceList,
) -> (PciResourceBar, PciResourceBar, PciResourceBar) {
    let mut bar0 = PciResourceBar::default();
    let mut bar1 = PciResourceBar::default();
    let mut bar2 = PciResourceBar::default();
    if list.is_null() {
        return (bar0, bar1, bar2);
    }

    let full_count = unsafe { (*list).count };
    if full_count == 0 {
        return (bar0, bar1, bar2);
    }

    let partial_list = unsafe { &(*list).list[0].partial_resource_list };
    let count = partial_list.count.min(32) as usize;
    let base_ptr = partial_list.partial_descriptors.as_ptr();

    let mut found = 0u32;
    for i in 0..count {
        let desc = unsafe { core::ptr::read_unaligned(base_ptr.add(i)) };
        let is_mem =
            desc.r#type == CM_RESOURCE_TYPE_MEMORY || desc.r#type == CM_RESOURCE_TYPE_MEMORY_LARGE;
        if !is_mem {
            continue;
        }
        let size = if desc.r#type == CM_RESOURCE_TYPE_MEMORY_LARGE {
            // WDK CM_RESOURCE_MEMORY_LARGE_{40,48,64} scaling bits (flags bits 9..11).
            if (desc.flags & 0x0200) != 0 {
                u64::from(desc.length) << 8
            } else if (desc.flags & 0x0400) != 0 {
                u64::from(desc.length) << 16
            } else if (desc.flags & 0x0800) != 0 {
                u64::from(desc.length) << 32
            } else {
                u64::from(desc.length)
            }
        } else {
            u64::from(desc.length)
        };

        let bar = PciResourceBar {
            bar_index: found,
            flags: u32::from(desc.flags),
            physical_address: desc.start,
            size,
        };
        if found == 0 {
            bar0 = bar;
        } else if found == 1 {
            bar1 = bar;
        } else if found == 2 {
            bar2 = bar;
            break;
        }
        found += 1;
    }

    (bar0, bar1, bar2)
}

unsafe extern "system" fn sync_query_iface_completion(
    _device: *mut DeviceObject,
    _irp: *mut Irp,
    context: Pvoid,
) -> NtStatusRaw {
    if !context.is_null() {
        unsafe { KeSetEvent(context.cast::<KEvent>(), 0, 0) };
    }
    STATUS_MORE_PROCESSING_REQUIRED
}

#[repr(C)]
struct FlrCompletionContext {
    event: KEvent,
    status: NtStatusRaw,
}

unsafe extern "system" fn flr_reset_completion(status: NtStatusRaw, context: Pvoid) {
    if !context.is_null() {
        let ctx = unsafe { &mut *context.cast::<FlrCompletionContext>() };
        ctx.status = status;
        unsafe { KeSetEvent(&mut ctx.event, 0, 0) };
    }
}

/// Invokes Windows `pci.sys`'s sanctioned `GUID_DEVICE_RESET_INTERFACE_STANDARD`
/// (`FunctionLevelDeviceReset`) on the GPU's PDO at `PASSIVE_LEVEL` so `pci.sys` cleanly saves
/// PCI config/BARs, asserts single-device FLR, and restores BARs without a VM reboot.
///
/// # Safety
/// Caller must unmap BAR0 before calling and must be at `IRQL == PASSIVE_LEVEL`.
#[inline(never)]
pub unsafe fn try_function_level_reset(pdo: *mut DeviceObject) -> NtStatusRaw {
    if pdo.is_null() {
        return STATUS_NOT_SUPPORTED_RAW;
    }
    let stack_size = unsafe { (*pdo).stack_size };
    if stack_size < 1 {
        klog::record(b"FlrNoStk", stack_size as u64, 0, 0, 0);
        return STATUS_NOT_SUPPORTED_RAW;
    }

    let irp = unsafe { IoAllocateIrp(stack_size, 0) };
    if irp.is_null() {
        return 0xC000_009Au32 as NtStatusRaw; // STATUS_INSUFFICIENT_RESOURCES
    }

    let mut iface = DeviceResetInterfaceStandardV2 {
        size: core::mem::size_of::<DeviceResetInterfaceStandardV2>() as u16,
        version: 2,
        _pad0: 0,
        context: core::ptr::null_mut(),
        interface_reference: None,
        interface_dereference: None,
        device_reset: None,
        supported_reset_types: 0,
        _pad1: 0,
        reserved: core::ptr::null_mut(),
        query_bus_specific_reset_info: None,
        device_bus_specific_reset: None,
    };
    let mut query_event = KEvent::zeroed();
    unsafe { KeInitializeEvent(&mut query_event, 0, 0) };

    unsafe {
        (*irp).io_status.status = STATUS_NOT_SUPPORTED_RAW;
        (*irp).io_status.information = 0;
        let next_sp = (*irp)
            .current_stack_location
            .sub(1)
            .cast::<IoStackLocationQueryInterface>();
        (*next_sp).major_function = IRP_MJ_PNP;
        (*next_sp).minor_function = IRP_MN_QUERY_INTERFACE;
        (*next_sp).flags = 0;
        (*next_sp).control = SL_INVOKE_ON_SUCCESS | SL_INVOKE_ON_ERROR | SL_INVOKE_ON_CANCEL;
        (*next_sp).interface_type = &GUID_DEVICE_RESET_INTERFACE_STANDARD;
        (*next_sp).size = core::mem::size_of::<DeviceResetInterfaceStandardV2>() as u16;
        (*next_sp).version = 2;
        (*next_sp).interface = (&mut iface as *mut DeviceResetInterfaceStandardV2).cast();
        (*next_sp).interface_specific_data = core::ptr::null_mut();
        (*next_sp).device_object = core::ptr::null_mut();
        (*next_sp).file_object = core::ptr::null_mut();
        (*next_sp).completion_routine = Some(sync_query_iface_completion);
        (*next_sp).context = (&mut query_event as *mut KEvent).cast();
    }

    let mut qst = unsafe { IofCallDriver(pdo, irp) };
    if qst == STATUS_PENDING {
        let timeout: i64 = -50_000_000; // 5 seconds
        let _ = unsafe {
            KeWaitForSingleObject((&mut query_event as *mut KEvent).cast(), 0, 0, 0, &timeout)
        };
        qst = unsafe { (*irp).io_status.status };
    }
    unsafe { IoFreeIrp(irp) };

    klog::record(
        b"FlrQry",
        u64::from(qst as u32),
        u64::from(iface.version),
        u64::from(iface.supported_reset_types),
        u64::from(iface.device_bus_specific_reset.is_some()),
    );
    if qst < 0 {
        return qst;
    }

    let mut reset_status = STATUS_NOT_SUPPORTED_RAW;

    // Prefer Version 2 bus-specific in-place PCI reset (`FunctionLevelDeviceResetInPlace` /
    // `FunctionLevelDeviceReset` / `SecondaryBusResetInPlace` / `SecondaryBusReset`).
    if let (Some(qbus), Some(do_bus_reset)) = (
        iface.query_bus_specific_reset_info,
        iface.device_bus_specific_reset,
    ) {
        let mut infos = [DeviceBusSpecificResetInfo {
            bus_type_guid: [0u8; 16],
            reset_type_supported: 0,
        }; 2];
        let mut count: u32 = 2;
        let bst = unsafe { qbus(iface.context, &mut count, infos.as_mut_ptr()) };
        let mask0 = if count >= 1 {
            infos[0].reset_type_supported
        } else {
            0
        };
        let mask1 = if count >= 2 {
            infos[1].reset_type_supported
        } else {
            0
        };
        klog::record(
            b"FlrBus",
            u64::from(bst as u32),
            u64::from(count),
            mask0,
            mask1,
        );
        if bst >= 0 && count >= 1 {
            // Select the highest-priority in-place PCI reset supported by `pci.sys`:
            // bit 5 = FunctionLevelDeviceResetInPlace, bit 0 = FunctionLevelDeviceReset,
            // bit 6 = SecondaryBusResetInPlace, bit 2 = SecondaryBusReset.
            let mut chosen: Option<(usize, u64)> = None;
            let priorities: [u64; 4] = [1 << 5, 1 << 0, 1 << 6, 1 << 2];
            for &bit in &priorities {
                for idx in 0..(count as usize).min(2) {
                    if (infos[idx].reset_type_supported & bit) != 0 {
                        chosen = Some((idx, bit));
                        break;
                    }
                }
                if chosen.is_some() {
                    break;
                }
            }
            if let Some((idx, bit)) = chosen {
                let mut flr_ctx = FlrCompletionContext {
                    event: KEvent::zeroed(),
                    status: 0,
                };
                unsafe { KeInitializeEvent(&mut flr_ctx.event, 0, 0) };
                let mut params = FunctionLevelDeviceResetParameters {
                    size: core::mem::size_of::<FunctionLevelDeviceResetParameters>() as u32,
                    _pad: 0,
                    device_reset_completion: Some(flr_reset_completion),
                    completion_context: (&mut flr_ctx as *mut FlrCompletionContext).cast(),
                };
                let mut flags: u64 = 0;
                // Only pass `params` for FLR variants (bits 0 / 5); SBR expects NULL ResetParameters.
                let param_ptr = if bit == (1 << 0) || bit == (1 << 5) {
                    (&mut params as *mut FunctionLevelDeviceResetParameters).cast()
                } else {
                    core::ptr::null_mut()
                };
                let mut rst = unsafe {
                    do_bus_reset(
                        iface.context,
                        &infos[idx].bus_type_guid,
                        bit,
                        &mut flags,
                        param_ptr,
                    )
                };
                if rst == STATUS_PENDING && !param_ptr.is_null() {
                    let timeout: i64 = -50_000_000;
                    let w = unsafe {
                        KeWaitForSingleObject(
                            (&mut flr_ctx.event as *mut KEvent).cast(),
                            0,
                            0,
                            0,
                            &timeout,
                        )
                    };
                    rst = if w == 0 { flr_ctx.status } else { w };
                }
                klog::record(
                    b"FlrDone",
                    u64::from(rst as u32),
                    bit,
                    u64::from(flr_ctx.status as u32),
                    0,
                );
                reset_status = rst;
            }
        }
    } else if (iface.supported_reset_types & 1) != 0 {
        if let Some(reset_fn) = iface.device_reset {
            let mut flr_ctx = FlrCompletionContext {
                event: KEvent::zeroed(),
                status: 0,
            };
            unsafe { KeInitializeEvent(&mut flr_ctx.event, 0, 0) };
            let mut params = FunctionLevelDeviceResetParameters {
                size: core::mem::size_of::<FunctionLevelDeviceResetParameters>() as u32,
                _pad: 0,
                device_reset_completion: Some(flr_reset_completion),
                completion_context: (&mut flr_ctx as *mut FlrCompletionContext).cast(),
            };
            let mut rst = unsafe {
                reset_fn(
                    iface.context,
                    0,
                    0,
                    (&mut params as *mut FunctionLevelDeviceResetParameters).cast(),
                )
            };
            if rst == STATUS_PENDING {
                let timeout: i64 = -50_000_000;
                let w = unsafe {
                    KeWaitForSingleObject(
                        (&mut flr_ctx.event as *mut KEvent).cast(),
                        0,
                        0,
                        0,
                        &timeout,
                    )
                };
                rst = if w == 0 { flr_ctx.status } else { w };
            }
            klog::record(
                b"FlrDone",
                u64::from(rst as u32),
                1,
                u64::from(flr_ctx.status as u32),
                0,
            );
            reset_status = rst;
        }
    }

    if let Some(deref_fn) = iface.interface_dereference {
        unsafe { deref_fn(iface.context) };
    }
    reset_status
}

/// Extracts the first two PCI memory BARs (BAR0 MMIO registers, BAR1 framebuffer aperture)
/// from a Windows PnP `CM_RESOURCE_LIST`.
pub unsafe fn extract_bars_from_cm_resource_list(
    list: *const CmResourceList,
) -> (PciResourceBar, PciResourceBar) {
    let (bar0, bar1, _bar2) = unsafe { extract_all_bars_from_cm_resource_list(list) };
    (bar0, bar1)
}
