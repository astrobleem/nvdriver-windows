//! WDDM 2.4 contiguous allocation ownership.
//! The CPU view is not a device logical address. Dxgkrnl owns the mapping.
//! This helper does not construct a GPU address from a CPU pointer or PFN.
//! Microsoft DXGKRNL_INTERFACE, DXGKARGCB_ALLOCATECONTIGUOUSMEMORY and
//! DXGKARGCB_FREECONTIGUOUSMEMORY describe this callback pair.

use crate::{dxgk::DxgkInterface, nt::{Handle, KeGetCurrentIrql, NtStatusRaw, Pvoid, PASSIVE_LEVEL}};
use core::{mem::{offset_of, size_of}, ptr::null_mut};
use nv_win_abi::{NtStatus, wddm::DXGKDDI_INTERFACE_VERSION_WDDM2_4};

#[repr(C)]
struct Allocate {
    bytes: usize,
    lowest: u64,
    highest: u64,
    boundary: u64,
    cache: u32,
    handle: Handle,
    memory: Pvoid,
}
#[repr(C)]
struct Free {
    handle: Handle,
}
type Request = unsafe extern "system" fn(Handle, *mut Allocate) -> NtStatusRaw;
type Release = unsafe extern "system" fn(Handle, *const Free) -> NtStatusRaw;
#[repr(C)]
struct Table {
    prefix: [u8; 0x170],
    allocate: Option<Request>,
    free: Option<Release>,
}
const _: () = {
    assert!(size_of::<Allocate>() == 0x38);
    assert!(offset_of!(Allocate, cache) == 0x20);
    assert!(offset_of!(Allocate, handle) == 0x28);
    assert!(offset_of!(Allocate, memory) == 0x30);
    assert!(size_of::<Free>() == 8);
    assert!(offset_of!(Table, allocate) == 0x170);
    assert!(offset_of!(Table, free) == 0x178);
    assert!(size_of::<Table>() == 0x180);
};

#[derive(Clone, Copy)]
pub(crate) struct Callbacks {
    adapter: Handle,
    allocate: Request,
    free: Release,
}
impl Callbacks {
    /// Safety: the supplied interface covers its reported size and remains
    /// valid until any allocation has been explicitly released.
    pub(crate) unsafe fn load(table: *const DxgkInterface, registered: u32) -> Option<Self> {
        let prefix = unsafe { table.as_ref() }?;
        if prefix.device_handle.is_null()
            || prefix.version.min(registered) < DXGKDDI_INTERFACE_VERSION_WDDM2_4
            || (prefix.size as usize) < size_of::<Table>()
        {
            return None;
        }
        let ext = unsafe { &*table.cast::<Table>() };
        Some(Self { adapter: prefix.device_handle, allocate: ext.allocate?, free: ext.free? })
    }
}

/// An explicitly released allocation slot. It deliberately does not call
/// the passive-only free callback implicitly: an unsuccessful release
/// remains owned and must be retried before the adapter is torn down.
#[must_use]
pub(crate) struct Slot {
    callbacks: Callbacks,
    handle: Handle,
    cpu: *mut u8,
    size: usize,
}
impl Slot {
    pub(crate) fn new(callbacks: Callbacks) -> Self {
        Self { callbacks, handle: null_mut(), cpu: null_mut(), size: 0 }
    }

    /// Safety: exclusive passive-level adapter operation. Only a CPU
    /// view is returned. Caller must not let the GPU access the memory
    /// through this helper, or manufacture a device address from it.
    pub(crate) unsafe fn allocate_cpu(
        &mut self, bytes: usize, lowest: u64, highest: u64, boundary: u64,
    ) -> Result<(), NtStatusRaw> {
        if unsafe { KeGetCurrentIrql() } != PASSIVE_LEVEL || !self.handle.is_null()
            || bytes == 0 || bytes > 16 * 1024 * 1024
            || !bytes.is_multiple_of(4096)
            || lowest > highest || (bytes as u64 - 1) > highest - lowest
            || (boundary != 0 && (!boundary.is_power_of_two() || (bytes as u64) > boundary))
        {
            return Err(NtStatus::INVALID_PARAMETER.raw());
        }
        let mut arg = Allocate {
            bytes, lowest, highest, boundary, cache: 1, // DXGK cached
            handle: null_mut(), memory: null_mut(),
        };
        let status = unsafe { (self.callbacks.allocate)(self.callbacks.adapter, &mut arg) };
        // Failed calls do not transfer ownership of output parameters.
        if status < 0 {
            return Err(status);
        }
        // On success retain the tracking handle even if the CPU view
        // is unexpectedly absent, so the caller can release it.
        self.handle = arg.handle;
        if self.handle.is_null() || arg.memory.is_null() {
            return Err(NtStatus::INVALID_PARAMETER.raw());
        }
        let cpu = arg.memory.cast::<u8>();
        // The service need not zero the allocation. Initialize before
        // providing a Rust byte slice, without emitting a SIMD memset.
        for i in 0..bytes {
            unsafe { core::ptr::write_volatile(cpu.add(i), 0); }
        }
        self.cpu = cpu;
        self.size = bytes;
        Ok(())
    }

    pub(crate) fn has_owner(&self) -> bool { !self.handle.is_null() }

    /// A CPU-only slice. No mapping or device address is exposed.
    pub(crate) fn cpu_bytes(&mut self) -> Option<&mut [u8]> {
        if self.cpu.is_null() || self.size == 0 || unsafe { KeGetCurrentIrql() } != PASSIVE_LEVEL {
            return None;
        }
        Some(unsafe { core::slice::from_raw_parts_mut(self.cpu, self.size) })
    }

    /// Safety: exclusive passive adapter operation with no outstanding
    /// access. Retain the handle on failure rather than reporting a free.
    pub(crate) unsafe fn release(&mut self) -> Result<(), NtStatusRaw> {
        if !self.has_owner() { return Ok(()); }
        if unsafe { KeGetCurrentIrql() } != PASSIVE_LEVEL { return Err(NtStatus::INVALID_PARAMETER.raw()); }
        self.cpu = null_mut();
        self.size = 0;
        let result = unsafe { (self.callbacks.free)(self.callbacks.adapter, &Free { handle: self.handle }) };
        if result < 0 { return Err(result); }
        self.handle = null_mut();
        Ok(())
    }
}
#[cfg(test)]
#[path = "../../../tests/miniport/contiguous.rs"]
mod tests;
