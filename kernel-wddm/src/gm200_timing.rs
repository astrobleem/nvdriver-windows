//! Windows timing services for a future, separately authenticated GM200 cold
//! startup owner. This module cannot obtain a BAR mapping, reset a GPU, or
//! admit StartDevice. The caller must be at PASSIVE_LEVEL with no spin lock.
//! WDK: KeQueryPerformanceCounter, KeStallExecutionProcessor,
//! KeDelayExecutionThread (documented relative 100-ns intervals).
use crate::nt::{
    KeDelayExecutionThread, KeGetCurrentIrql, KeQueryPerformanceCounter, KeStallExecutionProcessor,
};
use nv_win_abi::{NtStatus, NvStatus};
use nv_win_core::gpu::{pre_gsp::gm200_cold_pmu::Gm200ColdPmuHost, MmioAccess};

const UNITS_PER_SECOND: u64 = 10_000_000;
// Less than 50 us, but 256 such waits cover the 10-ms scrub window.
const SCRUB_STALL_US: u32 = 40;
const COMPLETION_DELAY_100NS: i64 = -10_000;

fn passive() -> Result<(), NvStatus> {
    if unsafe { KeGetCurrentIrql() } == 0 {
        Ok(())
    } else {
        Err(NvStatus::STATE_IN_USE)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Counter100ns {
    origin: u64,
    previous: u64,
    hz: u64,
}
impl Counter100ns {
    fn new(count: i64, frequency: i64) -> Result<Self, NvStatus> {
        let origin = u64::try_from(count).map_err(|_| NvStatus::NOT_SUPPORTED)?;
        let hz = u64::try_from(frequency).map_err(|_| NvStatus::NOT_SUPPORTED)?;
        if hz == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(Self {
            origin,
            previous: origin,
            hz,
        })
    }
    fn sample(&mut self, count: i64) -> Result<u64, NvStatus> {
        let count = u64::try_from(count).map_err(|_| NvStatus::TIMEOUT)?;
        if count < self.previous {
            return Err(NvStatus::TIMEOUT);
        }
        let delta = count.checked_sub(self.origin).ok_or(NvStatus::TIMEOUT)?;
        // Whole seconds and the remaining ticks are converted independently.
        // Refuse overflow, do not wrap/saturate or fabricate elapsed time.
        let whole = (delta / self.hz)
            .checked_mul(UNITS_PER_SECOND)
            .ok_or(NvStatus::TIMEOUT)?;
        let fraction = (delta % self.hz)
            .checked_mul(UNITS_PER_SECOND)
            .ok_or(NvStatus::TIMEOUT)?
            / self.hz;
        let value = whole.checked_add(fraction).ok_or(NvStatus::TIMEOUT)?;
        self.previous = count;
        Ok(value)
    }
}

/// Real WDK clock and wait primitives, intentionally separate from any MMIO
/// adapter owner. A future authentic host must delegate its timing methods
/// to this service and provide its own separately verified exclusive BAR.
pub struct Gm200StartupTiming {
    counter: Counter100ns,
}
impl Gm200StartupTiming {
    pub fn start() -> Result<Self, NvStatus> {
        passive()?;
        let mut hz = 0i64;
        let count = unsafe { KeQueryPerformanceCounter(&mut hz) };
        Ok(Self {
            counter: Counter100ns::new(count, hz)?,
        })
    }
    pub fn monotonic_100ns(&mut self) -> Result<u64, NvStatus> {
        passive()?;
        let count = unsafe { KeQueryPerformanceCounter(core::ptr::null_mut()) };
        self.counter.sample(count)
    }
    pub fn wait_short(&mut self) -> Result<(), NvStatus> {
        passive()?;
        unsafe { KeStallExecutionProcessor(SCRUB_STALL_US) };
        Ok(())
    }
    pub fn wait_completion_poll(&mut self) -> Result<(), NvStatus> {
        passive()?;
        // Kernel mode, nonalertable, bounded relative interval. A failure
        // or early completion is not proof that a poll completed normally.
        let status = unsafe { KeDelayExecutionThread(0, 0, &COMPLETION_DELAY_100NS) };
        if status == NtStatus::SUCCESS.raw() {
            Ok(())
        } else {
            Err(NvStatus::TIMEOUT)
        }
    }
}

/// Composition of the WDK clock with an already borrowed MMIO provider.
/// This type does not acquire MMIO, certify exclusive cold ownership or
/// admit a device. It has no production constructor until the separate
/// real Windows cold-owner path exists.
pub(crate) struct Gm200TimedHost<'a, M: MmioAccess> {
    mmio: &'a mut M,
    timing: Gm200StartupTiming,
}

impl<M: MmioAccess> MmioAccess for Gm200TimedHost<'_, M> {
    fn read32(&self, offset: u32) -> u32 {
        self.mmio.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) {
        self.mmio.write32(offset, value)
    }
}

impl<M: MmioAccess> Gm200ColdPmuHost for Gm200TimedHost<'_, M> {
    fn monotonic_100ns(&mut self) -> Result<u64, NvStatus> {
        self.timing.monotonic_100ns()
    }
    fn wait_short(&mut self) -> Result<(), NvStatus> {
        self.timing.wait_short()
    }
    fn wait_completion_poll(&mut self) -> Result<(), NvStatus> {
        self.timing.wait_completion_poll()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checked_qpc_conversion_preserves_fraction_and_rejects_bad_samples() {
        assert_eq!(Counter100ns::new(0, 0), Err(NvStatus::NOT_SUPPORTED));
        assert_eq!(Counter100ns::new(-1, 100), Err(NvStatus::NOT_SUPPORTED));
        let mut c = Counter100ns::new(1_000_000, 3_000_000).unwrap();
        assert_eq!(c.sample(1_000_000), Ok(0));
        assert_eq!(c.sample(1_000_001), Ok(3));
        assert_eq!(c.sample(2_500_000), Ok(5_000_000));
        assert_eq!(c.sample(2_499_999), Err(NvStatus::TIMEOUT));
        assert_eq!(c.sample(2_500_001), Ok(5_000_003));
        let mut overflow = Counter100ns::new(0, 1).unwrap();
        assert_eq!(overflow.sample(i64::MAX), Err(NvStatus::TIMEOUT));
    }
    #[test]
    fn real_wdk_clock_boundary_uses_relative_high_resolution_counter() {
        crate::host::set_irql(0);
        crate::host::set_ticks(1000);
        crate::host::QPC_STEP.set(0);
        let mut timing = Gm200StartupTiming::start().unwrap();
        crate::host::set_ticks(1456);
        assert_eq!(timing.monotonic_100ns(), Ok(456));
        crate::host::set_ticks(1455);
        assert_eq!(timing.monotonic_100ns(), Err(NvStatus::TIMEOUT));
        let reads = crate::host::QPC_READS.get();
        crate::host::timing_trace_begin();
        crate::host::set_irql(2);
        assert!(matches!(
            Gm200StartupTiming::start(),
            Err(NvStatus::STATE_IN_USE)
        ));
        assert_eq!(timing.monotonic_100ns(), Err(NvStatus::STATE_IN_USE));
        assert_eq!(timing.wait_short(), Err(NvStatus::STATE_IN_USE));
        assert_eq!(timing.wait_completion_poll(), Err(NvStatus::STATE_IN_USE));
        assert_eq!(crate::host::QPC_READS.get(), reads);
        crate::host::set_irql(0);
        crate::host::set_ticks(2000);
        assert_eq!(timing.monotonic_100ns(), Ok(1000));
        assert_eq!(timing.wait_short(), Ok(()));
        assert_eq!(timing.wait_completion_poll(), Ok(()));
        crate::host::set_timing_delay_status(0x101); // an early alert, not completion
        assert_eq!(timing.wait_completion_poll(), Err(NvStatus::TIMEOUT));
        crate::host::set_timing_delay_status(0);
        let (stalls, delays) = crate::host::timing_trace_end();
        assert_eq!(stalls, [40]);
        assert_eq!(delays, [(0, 0, -10_000), (0, 0, -10_000)]);
    }

    /// The Windows adapter consumes the existing provider, never opens
    /// a BAR or obtains ownership itself. This fixture is ordinary RAM.
    struct TestBus {
        word: u32,
        reads: core::cell::Cell<u32>,
        writes: u32,
    }

    impl MmioAccess for TestBus {
        fn read32(&self, offset: u32) -> u32 {
            assert_eq!(offset, 12);
            self.reads.set(self.reads.get() + 1);
            self.word
        }
        fn write32(&mut self, offset: u32, value: u32) {
            assert_eq!(offset, 12);
            self.writes += 1;
            self.word = value;
        }
    }

    #[test]
    fn windows_binding_satisfies_core_host_contract_without_acquiring_device() {
        crate::host::set_irql(0);
        crate::host::set_ticks(500);
        crate::host::QPC_STEP.set(0);
        let timing = Gm200StartupTiming::start().unwrap();
        let mut bus = TestBus {
            word: 7,
            reads: core::cell::Cell::new(0),
            writes: 0,
        };
        fn exercise(host: &mut impl Gm200ColdPmuHost) {
            assert_eq!(host.read32(12), 7);
            host.write32(12, 31);
            crate::host::set_ticks(1700);
            assert_eq!(host.monotonic_100ns(), Ok(1200));
            assert_eq!(host.wait_short(), Ok(()));
            assert_eq!(host.wait_completion_poll(), Ok(()));
            crate::host::set_irql(2);
            assert_eq!(host.monotonic_100ns(), Err(NvStatus::STATE_IN_USE));
            assert_eq!(host.wait_short(), Err(NvStatus::STATE_IN_USE));
            assert_eq!(host.wait_completion_poll(), Err(NvStatus::STATE_IN_USE));
            crate::host::set_irql(0);
        }
        crate::host::timing_trace_begin();
        {
            let mut bound = Gm200TimedHost {
                mmio: &mut bus,
                timing,
            };
            exercise(&mut bound);
        }
        assert_eq!(
            crate::host::timing_trace_end(),
            (std::vec![40], std::vec![(0, 0, -10_000)])
        );
        assert_eq!(bus.word, 31);
        assert_eq!(bus.reads.get(), 1);
        assert_eq!(bus.writes, 1);
    }
}
