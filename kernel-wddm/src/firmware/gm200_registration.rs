//! Driver lifetime registration for read-only GM200 package inspection.
//! The WDK rundown reference keeps the original DriverEntry object live
//! through the last synchronous file close. No device object or MMIO involved.
use crate::nt::{
    DriverObject, ExAcquireRundownProtection, ExInitializeRundownProtection,
    ExReleaseRundownProtection, ExWaitForRundownProtectionRelease, KeAreAllApcsDisabled,
    KeEnterCriticalRegion, KeGetCurrentIrql, KeLeaveCriticalRegion,
};
use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    ptr::null_mut,
    sync::atomic::{AtomicBool, AtomicPtr, Ordering},
};

pub(super) struct Registration {
    driver: AtomicPtr<DriverObject>,
    initialized: AtomicBool,
    // WDK EX_RUNDOWN_REF is a pointer-sized union, naturally aligned on x64.
    rundown: UnsafeCell<usize>,
}
// The WDK owns the rundown word; the pointer and publication marker are atomic.
unsafe impl Sync for Registration {}

impl Registration {
    pub(super) const fn new() -> Self {
        Self {
            driver: AtomicPtr::new(null_mut()),
            initialized: AtomicBool::new(false),
            rundown: UnsafeCell::new(0),
        }
    }
    /// Called once on successful DriverEntry, before unload can occur.
    pub(super) unsafe fn publish(&self, driver: *mut DriverObject) -> bool {
        if driver.is_null()
            || unsafe { KeGetCurrentIrql() } != 0
            || self
                .initialized
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return false;
        }
        unsafe { ExInitializeRundownProtection(self.rundown.get()) };
        self.driver.store(driver, Ordering::Release);
        true
    }
    /// Stop new acquisitions before waiting for existing readers. Driver unload
    /// owns this operation and is at PASSIVE_LEVEL, with no lease held itself.
    pub(super) unsafe fn unpublish(&self) {
        if !self.driver.swap(null_mut(), Ordering::AcqRel).is_null() {
            unsafe { ExWaitForRundownProtectionRelease(self.rundown.get()) };
        }
    }
    pub(super) fn acquire(&self) -> Option<Lease<'_>> {
        if unsafe { KeGetCurrentIrql() } != 0
            || unsafe { KeAreAllApcsDisabled() } != 0
            || self.driver.load(Ordering::Acquire).is_null()
        {
            return None;
        }
        // Critical regions leave special kernel APCs enabled. A guarded region
        // or a fast mutex must not span any synchronous ZwReadFile call.
        unsafe { KeEnterCriticalRegion() };
        if unsafe { ExAcquireRundownProtection(self.rundown.get()) } == 0 {
            unsafe { KeLeaveCriticalRegion() };
            return None;
        }
        let driver = self.driver.load(Ordering::Acquire);
        let lease = Lease {
            registration: self,
            driver,
            _thread_bound: PhantomData,
        };
        if driver.is_null() || unsafe { KeAreAllApcsDisabled() } != 0 {
            return None;
        }
        Some(lease)
    }
}

pub(super) struct Lease<'a> {
    registration: &'a Registration,
    driver: *mut DriverObject,
    // Enter/leave critical region must occur on the same thread.
    _thread_bound: PhantomData<*mut ()>,
}
impl Lease<'_> {
    pub(super) fn driver(&self) -> *mut DriverObject {
        self.driver
    }
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        unsafe {
            ExReleaseRundownProtection(self.registration.rundown.get());
            KeLeaveCriticalRegion();
        }
    }
}
