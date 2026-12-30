//! Clean-room Windows kernel coherent DMA allocation wrappers for `nvdriver_wddm.sys`.
//!
//! Uses `ntoskrnl.exe!MmAllocateContiguousMemorySpecifyCache`, `MmGetPhysicalAddress`,
//! and `MmFreeContiguousMemorySpecifyCache` (all verified statically imported by
//! `621.47` `nvlddmkm.sys`). Must be called at `IRQL <= APC_LEVEL` (alloc) /
//! `IRQL <= DISPATCH_LEVEL` (free).

pub(crate) mod physical;
pub(crate) mod contiguous;
pub mod policy;

use crate::nt::{
    MmAllocateContiguousMemorySpecifyCache, MmFreeContiguousMemorySpecifyCache,
    MmGetPhysicalAddress, MM_CACHED, MM_NON_CACHED, MM_WRITE_COMBINED,
};
use core::ffi::c_void;
use core::ptr;
use nv_win_core::gpu::gsp_boot::PageRun;

/// Default 47-bit physical DMA ceiling compatible with Blackwell/Hopper/Ada/Ampere GPU engines.
pub const DEFAULT_DMA_MAX_PHYS: u64 = 0x0000_7fff_ffff_ffff;

/// `FLCN_BAR0_PRIV_PRI_ERROR_CODE` (`0xbad0_0000` with mask `0xfff0_0000`, which includes
/// `FLCN_CSB_PRIV_PRI_ERROR_CODE` `0xbadf_0000`). GPU firmware reading a buffer address from a
/// 32-bit register (such as `MAILBOX0` for LibOS boot arguments on Booter chips) can mistake a
/// low-32-bit address in this window for a failed PRI read (`nvdriver/nvdriver` `807f0c52`, `#248`).
pub const PRI_ERROR_MASK: u32 = 0xfff0_0000;
pub const PRI_ERROR_CODE: u32 = 0xbad0_0000;

/// Returns `true` when the low 32 bits of `phys` fall inside the `0xbad0_0000..=0xbadf_ffff`
/// PRI-error pattern.
#[inline]
pub const fn is_pri_error_dma_addr(phys: u64) -> bool {
    ((phys as u32) & PRI_ERROR_MASK) == PRI_ERROR_CODE
}

/// Maximum number of `0xbadXXXXX`-matching allocations of `bytes` that can fit in the 1 MiB
/// PRI-error window (`(~PRI_ERROR_MASK + bytes) / bytes`, matching `nvdriver/nvdriver` `807f0c52`).
#[inline]
pub const fn max_pri_error_retries(bytes: usize) -> usize {
    if bytes == 0 {
        return 0;
    }
    let window_mask = (!PRI_ERROR_MASK) as usize;
    window_mask.saturating_add(bytes) / bytes
}

/// Allocates a contiguous DMA buffer whose physical address is non-zero and outside the
/// `0xbad0_0000..=0xbadf_ffff` PRI-error window (`#248`).
///
/// Refused buffers are held in an intrusive linked list (stored in each refused buffer's own
/// first pointer-sized slot, so stack usage stays O(1)) until a clean address is obtained or
/// `max_pri_error_retries(size)` matches have been rejected; all held buffers are freed before
/// returning so the allocator cannot simply recycle the same bad physical range across retries.
#[inline(never)]
unsafe fn alloc_outside_pri_error<A, F>(
    size: usize,
    mut alloc_raw: A,
    mut free_raw: F,
) -> Option<(*mut u8, u64)>
where
    A: FnMut() -> Option<(*mut c_void, u64)>,
    F: FnMut(*mut c_void),
{
    let left = max_pri_error_retries(size);
    let can_chain = size >= core::mem::size_of::<*mut c_void>();
    let mut held: *mut c_void = ptr::null_mut();
    let mut refused: usize = 0;
    let mut accepted: Option<(*mut u8, u64)> = None;

    while let Some((raw, phys)) = alloc_raw() {
        if raw.is_null() {
            break;
        }
        if phys == 0 {
            free_raw(raw);
            break;
        }
        if !is_pri_error_dma_addr(phys) {
            accepted = Some((raw.cast::<u8>(), phys));
            break;
        }
        if can_chain {
            unsafe { ptr::write_unaligned(raw.cast::<*mut c_void>(), held) };
            held = raw;
        } else {
            free_raw(raw);
        }
        let prev = refused;
        refused += 1;
        if prev == left {
            break;
        }
    }

    while !held.is_null() {
        let next = unsafe { ptr::read_unaligned(held.cast::<*mut c_void>()) };
        free_raw(held);
        held = next;
    }

    accepted
}

/// RAII handle to physically contiguous kernel-mode DMA memory allocated from `ntoskrnl.exe`.
pub struct DmaAllocation {
    va: *mut u8,
    phys: u64,
    size: usize,
    cache_type: u32,
}

impl DmaAllocation {
    /// Allocates zeroed physically contiguous coherent (cached) DMA memory below `max_phys`.
    ///
    /// # Safety
    /// Must be called at `IRQL <= APC_LEVEL` on Windows x64 kernel threads.
    pub unsafe fn alloc_coherent(size: usize, max_phys: u64) -> Option<Self> {
        unsafe { Self::alloc_with_cache(size, max_phys, MM_CACHED) }
    }

    /// Allocates zeroed physically contiguous uncached DMA memory below `max_phys`.
    ///
    /// # Safety
    /// Must be called at `IRQL <= APC_LEVEL` on Windows x64 kernel threads.
    pub unsafe fn alloc_uncached(size: usize, max_phys: u64) -> Option<Self> {
        unsafe { Self::alloc_with_cache(size, max_phys, MM_NON_CACHED) }
    }

    /// Allocates zeroed physically contiguous write-combined DMA memory below `max_phys`.
    ///
    /// # Safety
    /// Must be called at `IRQL <= APC_LEVEL` on Windows x64 kernel threads.
    pub unsafe fn alloc_write_combined(size: usize, max_phys: u64) -> Option<Self> {
        unsafe { Self::alloc_with_cache(size, max_phys, MM_WRITE_COMBINED) }
    }

    unsafe fn alloc_with_cache(size: usize, max_phys: u64, cache_type: u32) -> Option<Self> {
        if size == 0 || max_phys < 0x1000 {
            return None;
        }
        let (va, phys) = unsafe {
            alloc_outside_pri_error(
                size,
                || {
                    let raw =
                        MmAllocateContiguousMemorySpecifyCache(size, 0, max_phys, 0, cache_type);
                    if raw.is_null() {
                        None
                    } else {
                        Some((raw, MmGetPhysicalAddress(raw)))
                    }
                },
                |raw| MmFreeContiguousMemorySpecifyCache(raw, size, cache_type),
            )?
        };
        // Volatile u64 zero-fill avoids implicit SIMD/CRT memset emission in kernel mode.
        let words = size / 8;
        let wp = va.cast::<u64>();
        let mut w = 0usize;
        while w < words {
            unsafe { ptr::write_volatile(wp.add(w), 0) };
            w += 1;
        }
        let mut i = words * 8;
        while i < size {
            unsafe { ptr::write_volatile(va.add(i), 0) };
            i += 1;
        }
        Some(Self {
            va,
            phys,
            size,
            cache_type,
        })
    }

    #[inline]
    pub const fn phys_addr(&self) -> u64 {
        self.phys
    }

    #[inline]
    pub const fn size(&self) -> usize {
        self.size
    }

    #[inline]
    pub const fn as_ptr(&self) -> *const u8 {
        self.va
    }

    #[inline]
    pub const fn as_mut_ptr(&mut self) -> *mut u8 {
        self.va
    }

    /// Returns this contiguous allocation as a 4 KiB-aligned `PageRun` for Radix3 builders.
    #[inline]
    pub const fn as_page_run(&self) -> PageRun {
        let aligned_len = (self.size as u64) & !0xfff;
        PageRun::new(self.phys, aligned_len)
    }

    /// Returns a byte slice covering the allocated DMA buffer.
    ///
    /// # Safety
    /// Caller must ensure no concurrent GPU DMA writes race with CPU reads.
    pub unsafe fn as_bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.va, self.size) }
    }

    /// Returns a mutable byte slice covering the allocated DMA buffer.
    ///
    /// # Safety
    /// Caller must ensure exclusive access while writing to the DMA buffer.
    pub unsafe fn as_bytes_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.va, self.size) }
    }

    /// Explicitly frees the contiguous DMA allocation.
    pub fn free(&mut self) {
        if !self.va.is_null() {
            let p = self.va as *mut c_void;
            let sz = self.size;
            let ct = self.cache_type;
            self.va = ptr::null_mut();
            self.phys = 0;
            self.size = 0;
            unsafe { MmFreeContiguousMemorySpecifyCache(p, sz, ct) };
        }
    }
}

impl Drop for DmaAllocation {
    fn drop(&mut self) {
        self.free();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    #[test]
    fn pri_error_dma_addr_matches_exact_window_and_retry_counts() {
        assert!(!is_pri_error_dma_addr(0xbacf_f000));
        assert!(is_pri_error_dma_addr(0xbad0_0000));
        assert!(is_pri_error_dma_addr(0xbadf_d000));
        assert!(is_pri_error_dma_addr(0xbadf_f000));
        assert!(!is_pri_error_dma_addr(0xbae0_0000));
        assert!(is_pri_error_dma_addr(0x1_badf_d000));

        assert_eq!(max_pri_error_retries(4096), 256);
        assert_eq!(max_pri_error_retries(65536), 16);
        assert_eq!(max_pri_error_retries(1 << 20), 1);
    }

    #[test]
    fn alloc_outside_pri_error_holds_bad_buffers_and_frees_all_on_success_or_failure() {
        use core::cell::RefCell;

        struct MockAlloc {
            backing: Vec<[u8; 64]>,
            live: Vec<usize>,
            freed: Vec<usize>,
            next_slot: usize,
            reused_addr: Option<u64>,
        }

        // Stepping 64 KiB from 0xbad0_0000 produces 16 bad buffers then 0xbae0_0000.
        // Because refused buffers are held until the clean buffer is acquired, a mock allocator
        // that would otherwise immediately reuse freed addresses still advances past the window.
        let state = RefCell::new(MockAlloc {
            backing: std::vec![[0xabu8; 64]; 32],
            live: Vec::new(),
            freed: Vec::new(),
            next_slot: 0,
            reused_addr: None,
        });

        let res = unsafe {
            alloc_outside_pri_error(
                65536,
                || {
                    let mut st = state.borrow_mut();
                    let idx = st.next_slot;
                    let phys = st
                        .reused_addr
                        .take()
                        .unwrap_or_else(|| 0xbad0_0000 + (idx as u64) * 0x10000);
                    st.next_slot += 1;
                    st.live.push(idx);
                    Some((st.backing[idx].as_mut_ptr().cast::<c_void>(), phys))
                },
                |raw| {
                    let mut st = state.borrow_mut();
                    let idx = st
                        .backing
                        .iter_mut()
                        .position(|b| b.as_mut_ptr().cast::<c_void>() == raw)
                        .unwrap();
                    st.live.retain(|&x| x != idx);
                    st.freed.push(idx);
                    st.reused_addr = Some(0xbad0_0000 + (idx as u64) * 0x10000);
                },
            )
        };
        let st = state.borrow();
        let (ptr, phys) = res.expect("17th allocation outside 0xbadXXXXX must succeed");
        assert_eq!(phys, 0xbae0_0000);
        assert_eq!(ptr, st.backing[16].as_ptr() as *mut u8);
        assert_eq!(st.next_slot, 17);
        assert_eq!(st.freed.len(), 16);
        assert_eq!(st.live, [16]);

        // Constant bad address exhausts after `left + 1` (= 17 for 64 KiB) tries and frees all 17.
        for (addr, ok) in [
            (0xbacf_f000u64, true),
            (0xbad0_0000, false),
            (0xbadf_d000, false),
            (0xbadf_f000, false),
            (0xbae0_0000, true),
            (0x1_badf_d000, false),
        ] {
            let mut bufs: Vec<[u8; 64]> = std::vec![[0u8; 64]; 20];
            let mut calls = 0usize;
            let mut frees = 0usize;
            let got = unsafe {
                alloc_outside_pri_error(
                    65536,
                    || {
                        let i = calls;
                        calls += 1;
                        Some((bufs[i].as_mut_ptr().cast::<c_void>(), addr))
                    },
                    |_| frees += 1,
                )
            };
            assert_eq!(got.is_some(), ok, "addr {addr:#x}");
            assert_eq!(calls, if ok { 1 } else { 17 }, "addr {addr:#x}");
            assert_eq!(frees, if ok { 0 } else { 17 }, "addr {addr:#x}");
        }

        // OOM mid-retry frees every held buffer and returns None.
        let mut oom_bufs: Vec<[u8; 64]> = std::vec![[0u8; 64]; 4];
        let mut oom_calls = 0usize;
        let mut oom_frees = 0usize;
        let oom = unsafe {
            alloc_outside_pri_error(
                4096,
                || {
                    oom_calls += 1;
                    if oom_calls == 3 {
                        None
                    } else {
                        Some((
                            oom_bufs[oom_calls - 1].as_mut_ptr().cast::<c_void>(),
                            0xbadf_d000,
                        ))
                    }
                },
                |_| oom_frees += 1,
            )
        };
        assert!(oom.is_none());
        assert_eq!(oom_calls, 3);
        assert_eq!(oom_frees, 2);

        // phys == 0 after bad buffers frees both the zero-phys buffer and all held buffers.
        let mut z_bufs: Vec<[u8; 64]> = std::vec![[0u8; 64]; 4];
        let mut z_calls = 0usize;
        let mut z_frees = 0usize;
        let zero = unsafe {
            alloc_outside_pri_error(
                4096,
                || {
                    let i = z_calls;
                    z_calls += 1;
                    let phys = if i < 2 { 0xbad0_1000 } else { 0 };
                    Some((z_bufs[i].as_mut_ptr().cast::<c_void>(), phys))
                },
                |_| z_frees += 1,
            )
        };
        assert!(zero.is_none());
        assert_eq!(z_calls, 3);
        assert_eq!(z_frees, 3);
    }
}
