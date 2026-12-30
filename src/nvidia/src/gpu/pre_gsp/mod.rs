//! Pre-GSP native engine boot pipeline for Maxwell (`GM10x`/`GM20x`), Pascal (`GP10x`),
//! and Volta (`GV100`).
//!
//! Executes strictly `#![no_std]` + `#![forbid(unsafe_code)]`:
//! `VBIOS Devinit -> OBJMC Engine Reset/Enable -> OBJACR WPR1 + HS Bootstrap -> LS PMU Init ->
//! GR FECS/GPCCS Start + Context Discovery -> Compute Channel Ready`.
#![forbid(unsafe_code)]

pub mod acr;
pub mod falcon;
pub mod gm200_acr_metadata;
pub mod gm200_firmware_set;
pub mod gm200_gr_tables;
pub mod gm200_wpr_geometry;
pub mod gm200_cold_pmu;
pub mod gm200_devinit;
pub mod gr;
pub mod mc;
pub mod pmu;
pub mod state_probe;
pub mod vbios_devinit;

use crate::gpu::chip_arch::ArchFamily;
use crate::gpu::MmioAccess;
use acr::{bootstrap_acr, AcrBootstrapReceipt, AcrWprConfig};
use gr::{start_gr_fecs_and_discover_context, GrContextInfo};
use mc::{reset_and_enable_engines, McResetReceipt, PMC_ENABLE_CORE_MASK};
use nv_win_abi::NvStatus;
use pmu::{boot_and_parse_pmu_init, PmuInitState};
use vbios_devinit::ensure_devinit_posted;

/// Complete Pre-GSP native engine bring-up receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreGspBootReceipt {
    pub family: ArchFamily,
    pub devinit_ran_cold_post: bool,
    pub mc: McResetReceipt,
    pub acr: AcrBootstrapReceipt,
    pub pmu: PmuInitState,
    pub gr: GrContextInfo,
    pub compute_channel_ready: bool,
}

/// Runs the full Pre-GSP native engine boot pipeline for Maxwell, Pascal, or Volta using
/// caller-supplied microsecond clock and pause callbacks for the 4 s HS ACR halt wait.
pub fn boot_pre_gsp_gpu_timed(
    mmio: &mut impl MmioAccess,
    family: ArchFamily,
    acr_cfg: &AcrWprConfig,
    pmu_init_frame: &[u8],
    now_us: impl FnMut() -> u64,
    pause: impl FnMut(),
) -> Result<PreGspBootReceipt, NvStatus> {
    if !family.is_pre_gsp() {
        return Err(NvStatus::NOT_SUPPORTED);
    }

    let devinit_ran_cold_post = ensure_devinit_posted(mmio)?;
    let mc = reset_and_enable_engines(mmio, PMC_ENABLE_CORE_MASK)?;
    let acr = bootstrap_acr(mmio, family, acr_cfg, now_us, pause)?;
    let pmu = boot_and_parse_pmu_init(mmio, pmu_init_frame)?;
    let gr = start_gr_fecs_and_discover_context(mmio)?;

    Ok(PreGspBootReceipt {
        family,
        devinit_ran_cold_post,
        mc,
        acr,
        pmu,
        gr,
        compute_channel_ready: acr.ls_falcons_authorized && pmu.acknowledged && gr.fecs_ready,
    })
}

/// Runs the full Pre-GSP native engine boot pipeline for Maxwell, Pascal, or Volta with a
/// synthetic 1 ms-per-poll clock (for offline callers without a hardware timer).
pub fn boot_pre_gsp_gpu(
    mmio: &mut impl MmioAccess,
    family: ArchFamily,
    acr_cfg: &AcrWprConfig,
    pmu_init_frame: &[u8],
) -> Result<PreGspBootReceipt, NvStatus> {
    let clock = core::cell::Cell::new(0u64);
    boot_pre_gsp_gpu_timed(
        mmio,
        family,
        acr_cfg,
        pmu_init_frame,
        || clock.get(),
        || clock.set(clock.get().saturating_add(1_000)),
    )
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::chip_arch::{BootId, MmuFormat};
    use crate::gpu::gsp_boot::{driver_store_gsp_filename, GspAbiVersion};
    use falcon::{CPUCTL_HALTED, FALCON_CPUCTL, FALCON_MAILBOX0, PMU_BASE, SEC2_BASE};
    use gr::{FECS_MAILBOX0, FECS_METHOD_PUSH, LTC_COUNT_REG};
    use mc::NV_PCFG_PCI_COMMAND;
    use std::collections::BTreeMap;

    struct FakePreGspMmio {
        regs: BTreeMap<u32, u32>,
    }

    impl FakePreGspMmio {
        fn new(ltc_count: u32, cold_post: bool) -> Self {
            let mut regs = BTreeMap::new();
            regs.insert(
                vbios_devinit::REG_DEVINIT_COMPLETED,
                if cold_post {
                    0
                } else {
                    vbios_devinit::DEVINIT_COMPLETED_BIT
                },
            );
            regs.insert(NV_PCFG_PCI_COMMAND, 0x0010_0007);
            regs.insert(LTC_COUNT_REG, ltc_count);
            regs.insert(FECS_MAILBOX0, 1);
            Self { regs }
        }
    }

    impl MmioAccess for FakePreGspMmio {
        fn read32(&self, offset: u32) -> u32 {
            self.regs.get(&offset).copied().unwrap_or(0)
        }

        fn write32(&mut self, offset: u32, value: u32) {
            self.regs.insert(offset, value);
            // Simulate Falcon HS halt completion with MAILBOX0 = 0 on CPUCTL start.
            if offset == SEC2_BASE + FALCON_CPUCTL || offset == PMU_BASE + FALCON_CPUCTL {
                self.regs.insert(offset, CPUCTL_HALTED);
                self.regs
                    .insert(offset - FALCON_CPUCTL + FALCON_MAILBOX0, 0);
            }
            // Simulate FECS context buffer size responses on FECS_METHOD_PUSH.
            if offset == FECS_METHOD_PUSH {
                let sz = match value {
                    0x10 => 0x0018_0000, // main ctx
                    0x16 => 0x0001_0000, // zcull
                    0x25 => 0x0004_0000, // pm
                    0x1a => 0x0008_0000, // preempt
                    _ => 1,
                };
                self.regs.insert(FECS_MAILBOX0, sz);
            }
        }
    }

    #[test]
    fn wave13_pre_gsp_boot_pipeline_for_gm200_gp102_and_gv100() {
        let mut init_frame = [0u8; 40];
        pmu::encode_pmu_init_frame(&mut init_frame, 0x400, 0x500, 0x600);
        let acr_cfg = AcrWprConfig {
            wpr_base: 0x1_0000_0000,
            wpr_size: 0x0040_0000,
            instance_block_phys: 0x8000_0000,
            hs_bootvec: 0,
        };

        let cases = [
            (ArchFamily::Maxwell2, "PMU", 6u32, false),
            (ArchFamily::Pascal, "SEC2", 12u32, false),
            (ArchFamily::Volta, "SEC2", 16u32, true), // Cold-POST after VFIO FLR
        ];

        for (family, expected_host, ltcs, cold_post) in cases {
            let mut mmio = FakePreGspMmio::new(ltcs, cold_post);
            let receipt = boot_pre_gsp_gpu(&mut mmio, family, &acr_cfg, &init_frame).unwrap();
            assert_eq!(receipt.family, family);
            assert_eq!(receipt.devinit_ran_cold_post, cold_post);
            assert_eq!(receipt.acr.host_falcon, expected_host);
            assert!(receipt.acr.ls_falcons_authorized);
            assert!(receipt.pmu.acknowledged);
            assert_eq!(receipt.pmu.queues[0].dmem_offset, 0x400);
            assert_eq!(receipt.gr.ltc_count, ltcs);
            assert_eq!(receipt.gr.main_ctx_bytes, 0x0018_0000);
            assert!(receipt.compute_channel_ready);
        }

        // Verify VBIOS PCI expansion ROM + BIT Falcon Data token parser
        let mut rom = [0u8; 0x400];
        rom[0] = 0x55;
        rom[1] = 0xaa;
        rom[0x18..0x1a].copy_from_slice(&0x40u16.to_le_bytes());
        rom[0x40..0x44].copy_from_slice(b"PCIR");
        rom[0x50..0x52].copy_from_slice(&2u16.to_le_bytes()); // 1024 B
        rom[0x55] = 0x80; // last image
        rom[0x100..0x106].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        rom[0x108] = 12; // header size
        rom[0x109] = 6; // token size
        rom[0x10a] = 1; // token count
        rom[0x10c] = 0x70; // BIT_TOKEN_FALCON_DATA
        let rom_info = vbios_devinit::parse_vbios_rom(&rom).unwrap();
        assert_eq!(rom_info.image0_len, 1024);
        assert_eq!(rom_info.bit_header_offset, Some(0x100));
        assert!(rom_info.has_devinit_token);
    }

    #[test]
    fn wave13_multi_gen_matrix_maxwell_through_rubin() {
        let matrix = [
            (0x120u32, ArchFamily::Maxwell2, false, MmuFormat::Ver1, None),
            (0x132u32, ArchFamily::Pascal, false, MmuFormat::Ver2, None),
            (0x140u32, ArchFamily::Volta, false, MmuFormat::Ver2, None),
            (
                0x162u32,
                ArchFamily::Turing,
                true,
                MmuFormat::Ver2,
                Some("gsp_tu10x.bin"),
            ),
            (
                0x172u32,
                ArchFamily::Ampere,
                true,
                MmuFormat::Ver2,
                Some("gsp_ga10x.bin"),
            ),
            (
                0x192u32,
                ArchFamily::Ada,
                true,
                MmuFormat::Ver2,
                Some("gsp_ga10x.bin"),
            ),
            (
                0x180u32,
                ArchFamily::Hopper,
                true,
                MmuFormat::Ver3,
                Some("gsp_ga10x.bin"),
            ),
            (
                0x1b2u32,
                ArchFamily::Blackwell2,
                true,
                MmuFormat::Ver3,
                Some("gsp_ga10x.bin"),
            ),
            (
                0x1c0u32,
                ArchFamily::Rubin,
                true,
                MmuFormat::Ver3,
                Some("gsp_ga10x.bin"),
            ),
        ];

        for (chip_id, expected_family, uses_gsp, expected_mmu, expected_fw) in matrix {
            let boot42 = (chip_id << 20) | (0xa << 16) | (0x1 << 12);
            let id = BootId::decode(0, boot42);
            let family = id.arch_family().unwrap();
            assert_eq!(family, expected_family);
            assert_eq!(!family.is_pre_gsp(), uses_gsp);
            assert_eq!(family.mmu_format(), expected_mmu);
            let fw = driver_store_gsp_filename(family);
            assert_eq!(fw, expected_fw);
            let abi = if uses_gsp {
                GspAbiVersion::R620
            } else {
                GspAbiVersion::R580
            };
            assert_eq!(abi == GspAbiVersion::R620, uses_gsp);
        }
    }
}
