//! Read-only GM200 expansion-ROM metadata at an already refused StartDevice.
//! The Windows-owned callback, not BAR access or ROM mapping, is the sole
//! transport. No firmware bytes leave this scope, and no start is admitted.
use super::{DxgkDeviceInfo, DxgkInterface, WddmAdapterContext};
use crate::klog;
use crate::nt::{
    DeviceObject, ExAllocatePool2, ExFreePoolWithTag, Handle, KeGetCurrentIrql, NtStatusRaw, Pvoid,
    NVWIN_POOL_TAG, POOL_FLAG_NON_PAGED,
};
use nv_win_abi::{NtStatus, NvStatus};
use nv_win_core::gpu::chip_arch::ArchFamily;
use nv_win_core::gpu::pre_gsp::gm200_devinit::{
    with_validated_expansion_rom, DevinitRomMetadata, ExpansionRomInputError,
    Gm200DevinitSourceGeometry, Gm200ProjectedBoardGeometry, MAX_EXPANSION_ROM_INPUT,
};
use nv_win_core::gpu::ProbedIdentity;

// WDK 10.0.26100.0 dispmprt.h: DXGK_WHICHSPACE_ROM is PCI_WHICHSPACE_ROM;
// wdm.h defines the latter as 0x52696350. PASSIVE_LEVEL only.
const DXGK_WHICHSPACE_ROM: u32 = 0x5269_6350;
const M40_VENDOR: u16 = 0x10de;
const M40_DEVICE: u16 = 0x17fd;
pub(super) type ReadDeviceSpace =
    unsafe extern "system" fn(Handle, u32, Pvoid, u32, u32, *mut u32) -> NtStatusRaw;

/// This stack-local scope belongs to one StartDevice call. The receipt borrows
/// the scope, is not Copy/Clone, and is consumed before that call returns.
pub(super) struct StartScope<'a>(&'a DxgkInterface);
impl<'a> StartScope<'a> {
    pub(super) fn new(interface: &'a DxgkInterface) -> Self {
        Self(interface)
    }
}

pub(super) struct Owner<'a> {
    scope: &'a StartScope<'a>,
    context: *const WddmAdapterContext,
    pdo: *mut DeviceObject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RomError {
    Ineligible,
    Ownership,
    Allocation,
    Input(ExpansionRomInputError<NtStatusRaw>),
    Identity,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Metadata {
    pub extent: usize,
    pub devinit: DevinitRomMetadata,
    pub geometry: Result<Gm200DevinitSourceGeometry, NvStatus>,
    pub projected: Result<Gm200ProjectedBoardGeometry, NvStatus>,
}

pub(super) fn is_exact_target(identity: &ProbedIdentity) -> bool {
    identity.arch_family == ArchFamily::Maxwell2
        && identity.boot_id.chip_id == 0x120
        && identity.pci_device_id == M40_DEVICE
}

pub(super) fn is_exact_pci(ctx: &WddmAdapterContext) -> bool {
    let (vendor, device, _, _) =
        nv_win_core::hardware::pci_config_header_ids(&ctx.pci_snapshot.config);
    vendor == M40_VENDOR && device == M40_DEVICE
}

fn exact_interface(scope: &DxgkInterface, current: &DxgkInterface) -> bool {
    (scope.size as usize) >= core::mem::size_of::<DxgkInterface>()
        && current.size == scope.size
        && current.version == scope.version
        && !scope.device_handle.is_null()
        && current.device_handle == scope.device_handle
        && matches!(
            (scope.dxgk_cb_get_device_information, current.dxgk_cb_get_device_information),
            (Some(a), Some(b)) if core::ptr::fn_addr_eq(a, b)
        )
        && matches!(
            (scope.dxgk_cb_read_device_space, current.dxgk_cb_read_device_space),
            (Some(a), Some(b)) if core::ptr::fn_addr_eq(a, b)
        )
}

impl<'a> Owner<'a> {
    /// Construct only after the existing GetDeviceInformation callback and
    /// resource capture both completed, without changing their return statuses.
    pub(super) fn after_capture(
        scope: &'a StartScope<'a>,
        ctx: &WddmAdapterContext,
        info: &DxgkDeviceInfo,
        callback_status: NtStatusRaw,
    ) -> Option<Self> {
        let context = core::ptr::from_ref(ctx);
        let pdo = ctx.physical_device_object;
        if callback_status != NtStatus::SUCCESS.raw()
            || pdo.is_null()
            || info.miniport_device_context.cast_const() != context.cast()
            || info.physical_device_object != pdo
            || info.translated_resource_list.is_null()
            || !ctx.resources.active()
            || ctx.access.bound()
            || !exact_interface(scope.0, &ctx.dxgk_interface)
        {
            return None;
        }
        Some(Self {
            scope,
            context,
            pdo,
        })
    }

    // The receipt is usable only with the same still-owned, unbound adapter,
    // the same interface, and an independently captured exact M40 PCI identity.
    fn check_capture(
        &self,
        ctx: &WddmAdapterContext,
        pci_status: NtStatusRaw,
    ) -> Result<(), RomError> {
        if pci_status != NtStatus::SUCCESS.raw() || !is_exact_pci(ctx) {
            return Err(RomError::Ineligible);
        }
        if self.context != core::ptr::from_ref(ctx)
            || self.pdo != ctx.physical_device_object
            || !ctx.resources.active()
            || ctx.access.bound()
            || !exact_interface(self.scope.0, &ctx.dxgk_interface)
            || unsafe { KeGetCurrentIrql() } != 0
        {
            return Err(RomError::Ownership);
        }
        Ok(())
    }

    fn check(
        &self,
        ctx: &WddmAdapterContext,
        identity: &ProbedIdentity,
        pci_status: NtStatusRaw,
    ) -> Result<(), RomError> {
        if !is_exact_target(identity) {
            return Err(RomError::Ineligible);
        }
        self.check_capture(ctx, pci_status)
    }

    /// Borrow the same device-information receipt before ROM metadata
    /// inspection. Only the OS-translated BAR0 from this adapter may be
    /// mapped; the resulting mapping carries its original unmap owner.
    pub(super) unsafe fn map_bar0(
        &self,
        ctx: &mut WddmAdapterContext,
        pci_status: NtStatusRaw,
    ) -> NtStatusRaw {
        if self.check_capture(ctx, pci_status).is_err() {
            return NtStatus::NOT_SUPPORTED.raw();
        }
        let saved = self.scope.0;
        let (Some(map), Some(unmap), Some(current_map), Some(current_unmap)) = (
            saved.dxgk_cb_map_memory,
            saved.dxgk_cb_unmap_memory,
            ctx.dxgk_interface.dxgk_cb_map_memory,
            ctx.dxgk_interface.dxgk_cb_unmap_memory,
        ) else {
            return NtStatus::NOT_SUPPORTED.raw();
        };
        if !core::ptr::fn_addr_eq(map, current_map) || !core::ptr::fn_addr_eq(unmap, current_unmap)
        {
            return NtStatus::NOT_SUPPORTED.raw();
        }
        let bar = ctx.resources.memory(0);
        unsafe { ctx.bar0_map.map_wdk(bar, saved.device_handle, map, unmap) }
    }

    /// Consume a valid receipt. Caller holds exclusive StartDevice lifetime at
    /// PASSIVE_LEVEL, with no spin lock held. Only metadata is returned.
    #[inline(never)]
    pub(super) unsafe fn inspect(
        self,
        ctx: &WddmAdapterContext,
        identity: &ProbedIdentity,
        pci_status: NtStatusRaw,
    ) -> Result<Metadata, RomError> {
        self.check(ctx, identity, pci_status)?;
        let read = self
            .scope
            .0
            .dxgk_cb_read_device_space
            .ok_or(RomError::Ownership)?;
        let handle = self.scope.0.device_handle;
        let mut scratch = PoolScratch::allocate().ok_or(RomError::Allocation)?;
        inspect_metadata(scratch.as_mut(), |offset, dest| {
            let len = u32::try_from(dest.len()).map_err(|_| NtStatus::INVALID_PARAMETER.raw())?;
            let mut actual = 0u32;
            // SAFETY: synchronous callback from the still-owned adapter's
            // interface; dest is a slice of the scoped nonpaged allocation.
            let st = unsafe {
                read(
                    handle,
                    DXGK_WHICHSPACE_ROM,
                    dest.as_mut_ptr().cast(),
                    offset,
                    len,
                    &mut actual,
                )
            };
            if st != NtStatus::SUCCESS.raw() {
                return Err(st);
            }
            Ok(actual as usize)
        })
    }
}

/// Use only the existing bounded parser and the direct legacy PCIR identity
/// match. No raw payload or caller-provided consumer is exposed here.
fn inspect_metadata(
    scratch: &mut [u8],
    read: impl FnMut(u32, &mut [u8]) -> Result<usize, NtStatusRaw>,
) -> Result<Metadata, RomError> {
    with_validated_expansion_rom(scratch, read, |rom| {
        if !rom.matches_legacy_pci_identity(M40_VENDOR, M40_DEVICE) {
            return Err(RomError::Identity);
        }
        Ok(Metadata {
            extent: rom.extent_bytes(),
            devinit: rom.metadata(),
            geometry: rom.source_geometry(),
            projected: rom.projected_board_geometry(),
        })
    })
    .map_err(RomError::Input)?
}

struct PoolScratch(core::ptr::NonNull<u8>);
impl PoolScratch {
    fn allocate() -> Option<Self> {
        core::ptr::NonNull::new(
            unsafe {
                ExAllocatePool2(POOL_FLAG_NON_PAGED, MAX_EXPANSION_ROM_INPUT, NVWIN_POOL_TAG)
            }
            .cast(),
        )
        .map(Self)
    }
    fn as_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.0.as_ptr(), MAX_EXPANSION_ROM_INPUT) }
    }
}
impl Drop for PoolScratch {
    fn drop(&mut self) {
        for i in 0..MAX_EXPANSION_ROM_INPUT {
            // The existing parser clears its bounded scratch; additionally
            // ensure the kernel pool cannot retain transient ROM data.
            unsafe { core::ptr::write_volatile(self.0.as_ptr().add(i), 0) };
        }
        unsafe { ExFreePoolWithTag(self.0.as_ptr().cast(), NVWIN_POOL_TAG) };
    }
}

fn log_result(result: Result<Metadata, RomError>) {
    match result {
        Ok(m) => {
            klog::record(
                b"M40RomMeta",
                m.extent as u64,
                u64::from(m.devinit.devinit_tables.byte_length),
                u64::from(m.devinit.boot_scripts.byte_length),
                0,
            );
            // Additional source diagnostic only: no change in admission.
            match m.geometry {
                Ok(g) => {
                    klog::record(
                        b"M40RomApp",
                        u64::from(g.application.boot_bytes),
                        u64::from(g.application.code_bytes),
                        u64::from(g.application.data_bytes),
                        u64::from(g.instruction_zero_tail_bytes),
                    );
                    klog::record(
                        b"M40RomGeom",
                        u64::from(g.required_imem_end),
                        u64::from(g.initial_dmem_end),
                        u64::from(g.table_word_bytes),
                        u64::from(g.script_word_bytes),
                    );
                }
                Err(NvStatus(status)) => klog::record(b"M40RomNoApp", u64::from(status), 0, 0, 0),
            }
            match m.projected {
                Ok(g) => {
                    klog::record(
                        b"M40RomBoard",
                        u64::from(g.table_start),
                        u64::from(g.table_end),
                        u64::from(g.scripts_start),
                        u64::from(g.scripts_end),
                    );
                    klog::record(b"M40RomDmem", u64::from(g.required_dmem_end), 0, 0, 0);
                }
                Err(NvStatus(status)) => klog::record(b"M40RomNoBoard", u64::from(status), 0, 0, 0),
            }
        }
        Err(err) => {
            let (kind, detail) = match err {
                RomError::Ineligible => (1, 0),
                RomError::Ownership => (2, 0),
                RomError::Allocation => (3, 0),
                RomError::Input(ExpansionRomInputError::Transport(status)) => {
                    (4, u64::from(status as u32))
                }
                RomError::Input(ExpansionRomInputError::InexactRead) => (5, 0),
                RomError::Input(ExpansionRomInputError::InvalidMetadata(NvStatus(status))) => {
                    (6, u64::from(status))
                }
                RomError::Identity => (7, 0),
            };
            klog::record(b"M40RomRef", kind, detail, 0, 0);
        }
    }
}

/// Diagnostic only after the upstream gate has refused this specific adapter.
/// Success or failure of the metadata read must not change the gate status.
/// Other families never enter the read or log path.
#[inline(never)]
pub(super) unsafe fn refused_status(
    ctx: &WddmAdapterContext,
    owner: Option<Owner<'_>>,
    identity: &ProbedIdentity,
    pci_status: NtStatusRaw,
    status: NtStatus,
) -> NtStatusRaw {
    unsafe {refused_status_with_bundle(ctx,owner,identity,pci_status,status,crate::firmware::inspect_registered_gm200)}
}

pub(super) unsafe fn refused_status_with_bundle(
    ctx:&WddmAdapterContext,
    owner:Option<Owner<'_>>,
    identity:&ProbedIdentity,
    pci_status:NtStatusRaw,
    status:NtStatus,
    inspect:impl FnOnce()->Result<nv_win_core::gpu::pre_gsp::gm200_firmware_set::Gm200FirmwareGeometry,crate::firmware::Gm200BundleReadError>,
)->NtStatusRaw {
    if status == NtStatus::NOT_SUPPORTED && is_exact_target(identity) {
        let result = match owner {
            Some(owner) => unsafe { owner.inspect(ctx, identity, pci_status) },
            None => Err(RomError::Ownership),
        };
        if result.is_ok() {
            use crate::firmware::Gm200BundleReadError;
            match inspect() {
                Ok(g) => {
                    klog::record(b"M40FwShape", u64::from(g.footprint.used_bytes), u64::from(g.footprint.reserved_bytes), g.noncontext_records as u64, g.context_records as u64);
                    klog::record(b"M40FwTables", g.bundle_records as u64, g.method_records as u64, g.method_groups as u64, 0);
                }
                Err(Gm200BundleReadError::Directory(s)) => klog::record(b"M40FwDir", u64::from(s.raw() as u32), 0, 0, 0),
                Err(Gm200BundleReadError::Component { index, status }) => klog::record(b"M40FwFile", index as u64, u64::from(status.raw() as u32), 0, 0),
                Err(Gm200BundleReadError::Geometry(e)) => klog::record(b"M40FwShapeErr", e.stage as u64, u64::from(e.status.0), 0, 0),
                Err(Gm200BundleReadError::Preparation(s)) => klog::record(b"M40FwPrepare", u64::from(s.raw() as u32), 0, 0, 0),
            }
        }
        log_result(result);
    }
    status.raw()
}
