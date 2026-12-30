//! Offline timing, pool, DMA, BAR and spinlock primitives for the miniport tests.
//! No entry point, driver imports, hardware, display or device file access.
use crate::nt::{KSpinLock, Kirql};
use core::sync::atomic::{AtomicUsize, Ordering};

// SAFETY: these names match the extern declarations in nt.rs. The test
// executable does not link ntoskrnl or hal. Each lock points to a valid,
// aligned, zero-initialized usize accessed atomically while the tests run.
#[unsafe(no_mangle)]
unsafe extern "system" fn KeAcquireSpinLockRaiseToDpc(lock: *mut KSpinLock) -> Kirql {
    let lock = unsafe { AtomicUsize::from_ptr(lock) };
    while lock.swap(1, Ordering::Acquire) != 0 {
        std::thread::yield_now();
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "system" fn KeReleaseSpinLock(lock: *mut KSpinLock, _: Kirql) {
    unsafe { AtomicUsize::from_ptr(lock) }.store(0, Ordering::Release);
}

#[unsafe(no_mangle)]
unsafe extern "system" fn KeQueryPerformanceCounter(frequency: *mut i64) -> i64 {
    QPC_READS.set(QPC_READS.get() + 1);
    if !frequency.is_null() {
        unsafe { frequency.write(10_000_000) };
    }
    TEST_TICKS.replace(TEST_TICKS.get().wrapping_add(QPC_STEP.get()))
}

pub type Event = (u8, usize, Kirql);
pub fn trace_event(op: u8, address: usize) {
    TRACE.with_borrow_mut(|t| {
        if let Some(v) = t {
            v.push((op, address, TEST_IRQL.get()))
        }
    });
}
pub fn trace_begin() {
    TRACE.with_borrow_mut(|t| *t = Some(std::vec::Vec::new()))
}
pub fn trace_end() -> std::vec::Vec<Event> {
    TRACE.with_borrow_mut(|t| t.take().unwrap())
}

static ACTIVE_ADAPTER_CTX_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Serializes offline tests that publish or clear the process-global
/// `admin::ACTIVE_ADAPTER_CTX` pointer (directly or via `finish_start`).
pub(crate) fn lock_active_adapter_ctx() -> std::sync::MutexGuard<'static, ()> {
    ACTIVE_ADAPTER_CTX_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

std::thread_local! {
    static MAPPING: core::cell::Cell<(*mut u8, usize)> = const {core::cell::Cell::new((core::ptr::null_mut(),0))};
    static REPLIES: core::cell::Cell<Option<(u32, u64)>> = const {core::cell::Cell::new(None)};
    static REPLY_JUMP: core::cell::Cell<Option<u32>> = const {core::cell::Cell::new(None)};
    static AFTER_SEND: core::cell::Cell<Option<(u32, u32)>> = const {core::cell::Cell::new(None)};
    static TRACE:core::cell::RefCell<Option<std::vec::Vec<Event>>>=const {core::cell::RefCell::new(None)};
    // Queue waits must advance only with reads from this fixture's thread.
    static INTERRUPT_TIME: core::cell::Cell<u64> = const {core::cell::Cell::new(0)};
    static TEST_TICKS: core::cell::Cell<i64> = const {core::cell::Cell::new(0)};
    pub(crate) static QPC_STEP: core::cell::Cell<i64> = const {core::cell::Cell::new(0)};
    pub(crate) static QPC_READS: core::cell::Cell<u64> = const {core::cell::Cell::new(0)};
    static TEST_IRQL: core::cell::Cell<Kirql> = const {core::cell::Cell::new(0)};
    static TEST_ALL_APCS_DISABLED: core::cell::Cell<bool> = const {core::cell::Cell::new(false)};
    static CRITICAL_DEPTH: core::cell::Cell<u32> = const {core::cell::Cell::new(0)};
    static TIMING_CALLS: core::cell::RefCell<Option<(std::vec::Vec<u32>, std::vec::Vec<(i8, u8, i64)>)>> = const {core::cell::RefCell::new(None)};
    static TIMING_DELAY_STATUS: core::cell::Cell<crate::nt::NtStatusRaw> = const {core::cell::Cell::new(0)};

    static FAIL_AT: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    static BALANCE: core::cell::Cell<isize> = const { core::cell::Cell::new(0) };
}

pub fn set_ticks(value: i64) {
    TEST_TICKS.set(value)
}

pub fn set_irql(value: Kirql) {
    TEST_IRQL.set(value)
}

pub fn set_all_apcs_disabled(value: bool) {TEST_ALL_APCS_DISABLED.set(value)}
 pub fn critical_depth() -> u32 {CRITICAL_DEPTH.get()}

pub fn fail_next_allocation() {
    fail_allocation(1)
}

pub fn fail_allocation(n: usize) {
    FAIL_AT.set(n)
}
pub fn pool_balance() -> isize {
    BALANCE.get()
}

// Allocate zeroed, 16-byte aligned test objects and remember their lengths.
// Only invoked by the callback tests, never linked into the kernel image.
#[unsafe(no_mangle)]
unsafe extern "system" fn ExAllocatePool2(_: u64, n: usize, _: u32) -> crate::nt::Pvoid {
    let nfail = FAIL_AT.get();
    FAIL_AT.set(nfail.saturating_sub(1));
    if nfail == 1 {
        return core::ptr::null_mut();
    }
    let Some(layout) = n
        .checked_add(16)
        .and_then(|size| std::alloc::Layout::from_size_align(size, 16).ok())
    else {
        return core::ptr::null_mut();
    };
    let p = unsafe { std::alloc::alloc_zeroed(layout) };
    if p.is_null() {
        return p.cast();
    }
    unsafe {
        BALANCE.set(BALANCE.get() + 1);
        p.cast::<usize>().write(layout.size());
        p.add(16).cast()
    }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn ExFreePoolWithTag(ptr: crate::nt::Pvoid, _: u32) {
    let p = unsafe { ptr.cast::<u8>().sub(16) };
    let layout =
        std::alloc::Layout::from_size_align(unsafe { p.cast::<usize>().read() }, 16).unwrap();
    BALANCE.set(BALANCE.get() - 1);
    unsafe { std::alloc::dealloc(p, layout) };
}

#[unsafe(no_mangle)]
extern "system" fn KeQueryUnbiasedInterruptTime() -> u64 {
    // On this test thread only, publish each scripted response *after*
    // the corresponding command. A pre-existing response would correctly
    // be consumed by the unrelated-event drain during destruction.
    // A firmware that was silent for some requests and then answers: once
    // the command head reaches `at`, every reply up to it is published.
    if let Some(at) = REPLY_JUMP.get() {
        use nv_win_core::gpu::gsp_rpc::{
            NV_PGSP_QUEUE_HEAD_0 as HEAD, NV_PGSP_QUEUE_TAIL_0 as TAIL,
        };
        let (base, len) = MAPPING.get();
        if !base.is_null() && (HEAD.max(TAIL) as usize + 4) <= len {
            // SAFETY: as below.
            unsafe {
                if base.add(HEAD as usize).cast::<u32>().read_volatile() == at {
                    base.add(TAIL as usize).cast::<u32>().write_volatile(at);
                    REPLY_JUMP.set(None);
                }
            }
        }
    }
    if let Some((limit, _)) = REPLIES.get().filter(|&(_, at)| INTERRUPT_TIME.get() >= at) {
        use nv_win_core::gpu::gsp_rpc::{
            NV_PGSP_QUEUE_HEAD_0 as HEAD, NV_PGSP_QUEUE_TAIL_0 as TAIL,
        };
        let (base, len) = MAPPING.get();
        if !base.is_null() && (HEAD.max(TAIL) as usize + 4) <= len {
            // SAFETY: these offsets refer to aligned words in this thread's
            // synthetic mapping. MmUnmapIoSpace disconnects it before free.
            unsafe {
                let head = base.add(HEAD as usize).cast::<u32>().read_volatile();
                let tail = base.add(TAIL as usize).cast::<u32>();
                if head <= limit && head == tail.read_volatile().wrapping_add(1) {
                    tail.write_volatile(head);
                }
            }
        }
    }
    // A register the device changes once it has been sent a command.
    if let Some((offset, value)) = AFTER_SEND.get() {
        use nv_win_core::gpu::gsp_rpc::NV_PGSP_QUEUE_HEAD_0 as HEAD;
        let (base, len) = MAPPING.get();
        if !base.is_null() && (HEAD.max(offset) as usize + 4) <= len {
            // SAFETY: as above, aligned words of this thread's mapping.
            unsafe {
                if base.add(HEAD as usize).cast::<u32>().read_volatile() != 0 {
                    base.add(offset as usize)
                        .cast::<u32>()
                        .write_volatile(value);
                    AFTER_SEND.set(None);
                }
            }
        }
    }
    INTERRUPT_TIME.replace(INTERRUPT_TIME.get().wrapping_add(10))
}

// Only the queue tests use these mappings. The addresses are synthetic
// identifiers and every read/write goes to ordinary test process memory.
#[unsafe(no_mangle)]
unsafe extern "system" fn RtlCmDecodeMemIoResource(
    desc: *const crate::nt::CmPartialResourceDescriptor,
    start: *mut u64,
) -> u64 {
    let d = unsafe { desc.read_unaligned() };
    if !start.is_null() {
        unsafe { start.write(d.start) }
    };
    let shift = if d.r#type == 7 {
        match d.flags & 0xe00 {
            0x200 => 8,
            0x400 => 16,
            0x800 => 32,
            _ => 0,
        }
    } else {
        0
    };
    u64::from(d.length) << shift
}

#[unsafe(no_mangle)]
unsafe extern "system" fn MmMapIoSpace(_: u64, n: usize, _: u32) -> crate::nt::Pvoid {
    let p = unsafe { ExAllocatePool2(0, n, 0) };
    MAPPING.set((p.cast(), n));
    REPLIES.set(None);
    p
}

pub fn script_reply_tail(last: Option<u32>) {
    REPLIES.set(last.map(|limit| (limit, 0)))
}

pub fn reply_after_first_poll(limit: u32) {
    // Skip the initial time sample taken before the first queue read.
    REPLIES.set(Some((limit, INTERRUPT_TIME.get() + 10)))
}

/// Publishes every reply up to `at` when the command head reaches `at`.
pub fn script_reply_jump(at: u32) {
    REPLY_JUMP.set(Some(at))
}

/// The register takes this value once a command has been published.
pub fn script_register_after_send(offset: u32, value: u32) {
    AFTER_SEND.set(Some((offset, value)))
}

#[unsafe(no_mangle)]
unsafe extern "system" fn MmMapIoSpaceEx(_: u64, n: usize, _: u32) -> crate::nt::Pvoid {
    unsafe { ExAllocatePool2(0, n, 0) }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn MmUnmapIoSpace(p: crate::nt::Pvoid, _: usize) {
    if MAPPING.get().0 == p.cast() {
        REPLIES.set(None);
        AFTER_SEND.set(None);
        MAPPING.set((core::ptr::null_mut(), 0));
    }
    unsafe { ExFreePoolWithTag(p, 0) }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn MmAllocateContiguousMemorySpecifyCache(
    n: usize,
    _: u64,
    _: u64,
    _: u64,
    _: u32,
) -> crate::nt::Pvoid {
    unsafe { ExAllocatePool2(0, n, 0) }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn MmFreeContiguousMemorySpecifyCache(
    p: crate::nt::Pvoid,
    _: usize,
    _: u32,
) {
    unsafe { ExFreePoolWithTag(p, 0) }
}

#[unsafe(no_mangle)]
extern "system" fn MmGetPhysicalAddress(_: crate::nt::Pvoid) -> u64 {
    0x1000
}

#[unsafe(no_mangle)]
extern "system" fn IoGetCurrentProcess() -> crate::nt::Pvoid {
    1usize as crate::nt::Pvoid
}

#[unsafe(no_mangle)]
unsafe extern "system" fn MmCopyVirtualMemory(
    _source_process: crate::nt::Pvoid,
    source_address: *const u8,
    _target_process: crate::nt::Pvoid,
    target_address: *mut u8,
    buffer_size: usize,
    _previous_mode: u8,
    return_size: *mut usize,
) -> crate::nt::NtStatusRaw {
    if source_address.is_null() || target_address.is_null() || return_size.is_null() {
        return nv_win_abi::NtStatus::INVALID_PARAMETER.raw();
    }
    unsafe {
        core::ptr::copy_nonoverlapping(source_address, target_address, buffer_size);
        *return_size = buffer_size;
    }
    0
}

#[unsafe(no_mangle)]
extern "system" fn KfRaiseIrql(level: Kirql) -> Kirql {
    assert!(level >= TEST_IRQL.get());
    TEST_IRQL.replace(level)
}
#[unsafe(no_mangle)]
extern "system" fn KeLowerIrql(previous: Kirql) {
    assert!(previous <= TEST_IRQL.get());
    TEST_IRQL.set(previous);
}
#[unsafe(no_mangle)]
extern "system" fn KeGetCurrentIrql() -> Kirql {
    TEST_IRQL.get()
}

#[unsafe(no_mangle)]
extern "system" fn KeAreAllApcsDisabled() -> u8 {u8::from(TEST_ALL_APCS_DISABLED.get() || TEST_IRQL.get()>0)}
#[unsafe(no_mangle)]
extern "system" fn KeEnterCriticalRegion(){CRITICAL_DEPTH.set(CRITICAL_DEPTH.get()+1)}
#[unsafe(no_mangle)]
extern "system" fn KeLeaveCriticalRegion(){CRITICAL_DEPTH.set(CRITICAL_DEPTH.get().checked_sub(1).unwrap())}

// A host-only atomic model of WDK rundown ownership. Bit zero means closed;
// each live lease increments the remaining count by two.
#[unsafe(no_mangle)]
unsafe extern "system" fn ExInitializeRundownProtection(run_ref:*mut usize) {
    unsafe {core::sync::atomic::AtomicUsize::from_ptr(run_ref)}.store(0,core::sync::atomic::Ordering::Release);
}
#[unsafe(no_mangle)]
unsafe extern "system" fn ExAcquireRundownProtection(run_ref:*mut usize)->u8 {
    use core::sync::atomic::Ordering::*;
    assert!(CRITICAL_DEPTH.get()>0);
    let a=unsafe{core::sync::atomic::AtomicUsize::from_ptr(run_ref)};
    let mut n=a.load(Acquire);
    loop {
        if n&1!=0 {return 0;}
        let Some(next)=n.checked_add(2) else {return 0;};
        match a.compare_exchange_weak(n,next,AcqRel,Acquire){Ok(_)=>return 1,Err(actual)=>n=actual}
    }
}
#[unsafe(no_mangle)]
unsafe extern "system" fn ExReleaseRundownProtection(run_ref:*mut usize){
    assert!(CRITICAL_DEPTH.get()>0);
    let n=unsafe{core::sync::atomic::AtomicUsize::from_ptr(run_ref)}.fetch_sub(2,core::sync::atomic::Ordering::AcqRel);
    assert!(n>=2);
}
#[unsafe(no_mangle)]
unsafe extern "system" fn ExWaitForRundownProtectionRelease(run_ref:*mut usize){
    use core::sync::atomic::Ordering::*;
    let a=unsafe{core::sync::atomic::AtomicUsize::from_ptr(run_ref)};
    a.fetch_or(1,AcqRel);
    while a.load(Acquire)!=1 {std::thread::yield_now();}
}

pub fn timing_trace_begin() {
    TIMING_CALLS.with_borrow_mut(|t| *t = Some((std::vec::Vec::new(), std::vec::Vec::new())));
}
pub fn timing_trace_end() -> (std::vec::Vec<u32>, std::vec::Vec<(i8, u8, i64)>) {
    TIMING_CALLS.with_borrow_mut(|t| t.take().unwrap())
}
pub fn set_timing_delay_status(status: crate::nt::NtStatusRaw) {
    TIMING_DELAY_STATUS.set(status);
}
#[unsafe(no_mangle)]
extern "system" fn KeStallExecutionProcessor(us: u32) {
    TIMING_CALLS.with_borrow_mut(|t| {
        if let Some((stalls, _)) = t {
            stalls.push(us);
        }
    });
}

#[unsafe(no_mangle)]
extern "system" fn KeDelayExecutionThread(
    mode: i8,
    alertable: u8,
    interval: *const i64,
) -> crate::nt::NtStatusRaw {
    trace_event(9, QPC_READS.get() as usize);
    TIMING_CALLS.with_borrow_mut(|t| {
        if let Some((_, delays)) = t {
            assert!(!interval.is_null());
            delays.push((mode, alertable, unsafe { *interval }));
        }
    });
    TIMING_DELAY_STATUS.get()
}

#[unsafe(no_mangle)]
extern "system" fn PsGetCurrentProcessId() -> crate::nt::Handle {
    std::process::id() as usize as crate::nt::Handle
}

/// The fake caller state is per thread: the miniport calls these fakes on the thread of the
/// test that issued the request, so one test's caller never leaks into a test running beside it.
pub struct CallerCell(&'static std::thread::LocalKey<core::cell::Cell<u32>>);

impl CallerCell {
    pub fn store<T: Into<u32>>(&self, value: T, _: Ordering) {
        self.0.with(|cell| cell.set(value.into()));
    }

    pub fn load(&self, _: Ordering) -> u32 {
        self.0.with(core::cell::Cell::get)
    }
}

std::thread_local! {
    static CALLER_IS_ADMIN_CELL: core::cell::Cell<u32> = const { core::cell::Cell::new(1) };
    static CLIENT_LEVEL_CELL: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
    static CLIENT_IS_ADMIN_CELL: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
    static SUBJECT_CAPTURES_CELL: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
}

/// What the fake primary token answers to `SeTokenIsAdmin`. Tests that need an unelevated
/// caller clear it and restore it.
pub static CALLER_IS_ADMIN: CallerCell = CallerCell(&CALLER_IS_ADMIN_CELL);
/// An impersonating caller: 0 = the thread has no client token, otherwise the
/// `SECURITY_IMPERSONATION_LEVEL` of its client token plus one (1 = anonymous,
/// 2 = identification, 3 = impersonation, 4 = delegation).
pub static CLIENT_LEVEL_PLUS_ONE: CallerCell = CallerCell(&CLIENT_LEVEL_CELL);
/// What the fake client token answers to `SeTokenIsAdmin`.
pub static CLIENT_IS_ADMIN: CallerCell = CallerCell(&CLIENT_IS_ADMIN_CELL);
/// Captures taken and not yet released.
pub static SUBJECT_CAPTURES: CallerCell = CallerCell(&SUBJECT_CAPTURES_CELL);

/// Distinct fake token addresses, so that `SeTokenIsAdmin` answers for the token it is given.
const PRIMARY_TOKEN: usize = 0x1000;
const CLIENT_TOKEN: usize = 0x2000;

#[unsafe(no_mangle)]
unsafe extern "system" fn SeCaptureSubjectContext(subject: *mut crate::nt::SecuritySubjectContext) {
    SUBJECT_CAPTURES_CELL.with(|cell| cell.set(cell.get() + 1));
    // A process token always; a client token when the test makes the thread impersonate.
    unsafe { (*subject).primary_token = PRIMARY_TOKEN as crate::nt::Pvoid };
    let level = CLIENT_LEVEL_PLUS_ONE.load(Ordering::SeqCst);
    if level != 0 {
        unsafe {
            (*subject).client_token = CLIENT_TOKEN as crate::nt::Pvoid;
            (*subject).impersonation_level = level - 1;
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn SeReleaseSubjectContext(_: *mut crate::nt::SecuritySubjectContext) {
    SUBJECT_CAPTURES_CELL.with(|cell| cell.set(cell.get() - 1));
}

#[unsafe(no_mangle)]
extern "system" fn SeTokenIsAdmin(token: crate::nt::Pvoid) -> u8 {
    match token as usize {
        PRIMARY_TOKEN => u8::from(CALLER_IS_ADMIN.load(Ordering::SeqCst) != 0),
        CLIENT_TOKEN => u8::from(CLIENT_IS_ADMIN.load(Ordering::SeqCst) != 0),
        _ => 0,
    }
}

/// The number of installed process callbacks. The real call fails with
/// STATUS_INVALID_PARAMETER for a second install or an unknown removal.
pub static PROCESS_CALLBACKS: AtomicUsize = AtomicUsize::new(0);

#[unsafe(no_mangle)]
unsafe extern "system" fn PsSetCreateProcessNotifyRoutineEx(
    _: crate::nt::CreateProcessNotifyEx,
    remove: u8,
) -> crate::nt::NtStatusRaw {
    let from = usize::from(remove != 0);
    match PROCESS_CALLBACKS.compare_exchange(from, 1 - from, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => 0,
        Err(_) => 0xc000_000d_u32 as i32,
    }
}

// The fixture distinguishes the worker object from dispatcher mutexes.
#[unsafe(no_mangle)]
unsafe extern "system" fn KeInitializeMutex(m: crate::nt::Pvoid, level: u32) {
    debug_assert_eq!(level, 0);
    unsafe { m.cast::<usize>().write(0) };
}
#[unsafe(no_mangle)]
unsafe extern "system" fn KeWaitForSingleObject(
    m: crate::nt::Pvoid,
    reason: u32,
    mode: i8,
    alert: u8,
    timeout: *const i64,
) -> i32 {
    debug_assert_eq!((reason, mode, alert), (0, 0, 0));
    if let Some(status) = worker::try_join(m) {
        return status;
    }
    trace_event(1, m as usize);
    let word = unsafe { AtomicUsize::from_ptr(m.cast()) };
    if !timeout.is_null() {
        // A timed wait on the fixture: one attempt, then STATUS_TIMEOUT.
        debug_assert!(unsafe { timeout.read() } <= 0);
        return if word.swap(1, Ordering::Acquire) == 0 {
            0
        } else {
            0x102
        };
    }
    while word.swap(1, Ordering::Acquire) != 0 {
        std::thread::yield_now();
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "system" fn KeReleaseMutex(m: crate::nt::Pvoid, wait: u8) -> i32 {
    debug_assert_eq!(wait, 0);
    trace_event(2, m as usize);
    let old = unsafe { AtomicUsize::from_ptr(m.cast()) }.swap(0, Ordering::Release);
    debug_assert_eq!(old, 1);
    0
}

#[unsafe(no_mangle)]
unsafe extern "system" fn KeInitializeSpinLock(lock: *mut KSpinLock) {
    unsafe {
        lock.write(0);
    }
}
#[unsafe(no_mangle)]
unsafe extern "system" fn KeAcquireInStackQueuedSpinLock(
    lock: *mut KSpinLock,
    handle: *mut crate::nt::KLockQueueHandle,
) {
    unsafe {
        let old = TEST_IRQL.replace(crate::nt::DISPATCH_LEVEL);
        KeAcquireSpinLockRaiseToDpc(lock);
        handle.write(crate::nt::KLockQueueHandle {
            next: core::ptr::null_mut(),
            lock,
            old_irql: old,
        });
    }
    trace_event(3, lock as usize);
}
#[unsafe(no_mangle)]
unsafe extern "system" fn KeReleaseInStackQueuedSpinLock(handle: *mut crate::nt::KLockQueueHandle) {
    unsafe {
        trace_event(4, (*handle).lock as usize);
        KeReleaseSpinLock((*handle).lock, (*handle).old_irql);
        TEST_IRQL.set((*handle).old_irql);
    }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn KeClearEvent(event: *mut crate::nt::KEvent) {
    assert!(TEST_IRQL.get() <= 2);
    trace_event(8, event as usize);
    unsafe { AtomicUsize::from_ptr(event.cast::<usize>()) }.store(0, Ordering::Release);
}

#[unsafe(no_mangle)]
unsafe extern "system" fn KeSetEvent(
    event: *mut crate::nt::KEvent,
    increment: i32,
    wait: u8,
) -> i32 {
    assert_eq!((increment, wait), (0, 0));
    assert!(TEST_IRQL.get() <= 2);
    trace_event(7, event as usize);
    // Model the notification bit only in the synthetic event storage.
    unsafe { AtomicUsize::from_ptr(event.cast::<usize>()) }.swap(1, Ordering::AcqRel) as i32
}

#[unsafe(no_mangle)]
unsafe extern "system" fn KeAcquireSpinLockAtDpcLevel(lock: *mut KSpinLock) {
    assert_eq!(TEST_IRQL.get(), 2);
    unsafe { KeAcquireSpinLockRaiseToDpc(lock) };
}

#[unsafe(no_mangle)]
unsafe extern "system" fn KeReleaseSpinLockFromDpcLevel(lock: *mut KSpinLock) {
    assert_eq!(TEST_IRQL.get(), 2);
    unsafe { KeReleaseSpinLock(lock, 2) };
}

#[path = "worker.rs"]
pub mod worker;

#[test]
fn unrelated_fixtures_cannot_expire_an_in_flight_wait() {
    let start = KeQueryUnbiasedInterruptTime();
    std::thread::spawn(|| {
        let first = KeQueryUnbiasedInterruptTime();
        for _ in 0..5000 {
            KeQueryUnbiasedInterruptTime();
        }
        assert_eq!(KeQueryUnbiasedInterruptTime() - first, 50_010);
    })
    .join()
    .unwrap();
    assert_eq!(KeQueryUnbiasedInterruptTime() - start, 10);
}
