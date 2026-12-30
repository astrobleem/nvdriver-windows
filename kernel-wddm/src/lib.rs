//! `nvdriver_wddm.sys` — 100% pure `#![no_std]` Rust Windows WDDM kernel-mode miniport driver.
//!
//! Windows counterpart to `nvdriver/kernel-open/`, with zero C/C++ driver code.
#![no_std]

pub mod admin;
pub mod bar1;
pub mod dma;
pub mod dxgk;
pub mod firmware;
pub mod gm200_timing;
pub mod gsp_session;
pub mod hw_exec;
#[cfg(not(test))]
mod intrinsics;
pub mod klog;
pub mod nt;
pub mod pci;
pub mod process_exit;
pub mod sync;

#[cfg(test)]
extern crate std;
#[cfg(test)]
#[path = "../../tests/miniport/host.rs"]
mod host;

#[cfg(not(test))]
use core::panic::PanicInfo;
#[cfg(not(test))]
use dxgk::initialize_miniport_driver;
#[cfg(not(test))]
use nt::{DriverObject, KeBugCheckEx, NtStatusRaw, UnicodeString, NVWIN_PANIC_BUGCHECK};

/// Kernel driver entry point (`IMAGE_SUBSYSTEM_NATIVE`, `/ENTRY:DriverEntry`).
#[cfg(not(test))]
#[unsafe(no_mangle)]
extern "system" fn DriverEntry(
    driver_object: *mut DriverObject,
    registry_path: *const UnicodeString,
) -> NtStatusRaw {
    unsafe { initialize_miniport_driver(driver_object, registry_path) }.raw()
}

#[cfg(not(test))]
#[panic_handler]
fn kernel_panic(info: &PanicInfo<'_>) -> ! {
    let line = info.location().map_or(0usize, |l| l.line() as usize);
    unsafe { KeBugCheckEx(NVWIN_PANIC_BUGCHECK, line, 0, 0, 0) }
}
