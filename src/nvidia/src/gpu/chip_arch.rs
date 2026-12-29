//! Multi-architecture GPU chip identity decoder aligned 1:1 with `nvdriver/src/nvidia/src/gpu/chip_arch.rs`.
//!
//! Bit-exact decoding of `PMC_BOOT_0` (`0x0`) and `PMC_BOOT_42` (`0xa00`) matches `_nv030823rm`.

/// `NV_PMC_BOOT_0` BAR0 register offset.
pub const NV_PMC_BOOT_0: u32 = 0x0000_0000;
/// `NV_PMC_BOOT_42` BAR0 register offset.
pub const NV_PMC_BOOT_42: u32 = 0x0000_0a00;

/// Decoded `PMC_BOOT_0` + `PMC_BOOT_42` identity tuple.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootId {
    pub architecture: u32,
    pub implementation: u32,
    pub chip_id: u32,
    pub major_rev: u32,
    pub minor_rev: u32,
    pub minor_ext_rev: u32,
    pub boot0_arch: u32,
    pub boot0_impl: u32,
    pub boot0_major: u32,
    pub boot0_minor: u32,
}

impl BootId {
    /// Exact `_nv030823rm` decode of `(PMC_BOOT_0, PMC_BOOT_42)`.
    pub const fn decode(boot0: u32, boot42: u32) -> Self {
        let arch_impl_42 = boot42 >> 20;
        Self {
            architecture: arch_impl_42 & 0x3f0,
            implementation: arch_impl_42 & 0xf,
            chip_id: arch_impl_42 & 0x3ff,
            major_rev: (boot42 >> 16) & 0xf,
            minor_rev: (boot42 >> 12) & 0xf,
            minor_ext_rev: (boot42 >> 8) & 0xf,
            boot0_arch: (((boot0 >> 3) & 0x20) | ((boot0 >> 24) & 0x1f)) << 4,
            boot0_impl: (boot0 >> 20) & 0xf,
            boot0_major: (boot0 >> 4) & 0xf,
            boot0_minor: boot0 & 0xf,
        }
    }

    /// 6-bit `PMC_BOOT_42` architecture number (`0x11..=0x1c`).
    pub const fn boot42_arch(&self) -> u32 {
        self.architecture >> 4
    }

    pub const fn arch_family(&self) -> Option<ArchFamily> {
        ArchFamily::from_boot42_arch(self.boot42_arch())
    }
}

/// GMMU page-table format version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmuFormat {
    Ver1,
    Ver2,
    Ver3,
}

/// GPU architecture families supported across `nvdriver` and `nvdriver-windows`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchFamily {
    Maxwell1,
    Maxwell2,
    Pascal,
    Volta,
    Turing,
    Ampere,
    Hopper,
    Ada,
    Blackwell1,
    Blackwell2,
    Rubin,
}

impl ArchFamily {
    pub const fn from_boot42_arch(arch: u32) -> Option<Self> {
        match arch {
            0x11 => Some(Self::Maxwell1),
            0x12 => Some(Self::Maxwell2),
            0x13 => Some(Self::Pascal),
            0x14 | 0x15 => Some(Self::Volta),
            0x16 => Some(Self::Turing),
            0x17 => Some(Self::Ampere),
            0x18 => Some(Self::Hopper),
            0x19 => Some(Self::Ada),
            0x1a => Some(Self::Blackwell1),
            0x1b => Some(Self::Blackwell2),
            0x1c => Some(Self::Rubin),
            _ => None,
        }
    }

    pub const fn mmu_format(self) -> MmuFormat {
        match self {
            Self::Maxwell1 | Self::Maxwell2 => MmuFormat::Ver1,
            Self::Pascal | Self::Volta | Self::Turing | Self::Ampere | Self::Ada => MmuFormat::Ver2,
            Self::Hopper | Self::Blackwell1 | Self::Blackwell2 | Self::Rubin => MmuFormat::Ver3,
        }
    }

    pub const fn is_pre_gsp(self) -> bool {
        matches!(
            self,
            Self::Maxwell1 | Self::Maxwell2 | Self::Pascal | Self::Volta
        )
    }

    pub const fn requires_gsp(self) -> bool {
        matches!(
            self,
            Self::Hopper | Self::Blackwell1 | Self::Blackwell2 | Self::Rubin
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_gsp_startup_classification_includes_all_pre_gsp_families_only() {
        for arch in [
            ArchFamily::Maxwell1,
            ArchFamily::Maxwell2,
            ArchFamily::Pascal,
            ArchFamily::Volta,
        ] {
            assert!(arch.is_pre_gsp());
        }
        for arch in [
            ArchFamily::Turing,
            ArchFamily::Ampere,
            ArchFamily::Hopper,
            ArchFamily::Ada,
            ArchFamily::Blackwell1,
            ArchFamily::Blackwell2,
            ArchFamily::Rubin,
        ] {
            assert!(!arch.is_pre_gsp());
        }
    }

    #[test]
    fn decodes_gb202_rtx_5090_and_gv100() {
        // Synthetic GB202 A1 PMC_BOOT_42: arch=0x1b, impl=0x2, major=0xa, minor=0x1
        let gb202_boot42 = (0x1b2_u32 << 20) | (0xa << 16) | (0x1 << 12);
        let id = BootId::decode(0, gb202_boot42);
        assert_eq!(id.boot42_arch(), 0x1b);
        assert_eq!(id.implementation, 0x2);
        assert_eq!(id.chip_id, 0x1b2);
        assert_eq!(id.major_rev, 0xa);
        assert_eq!(id.minor_rev, 0x1);
        assert_eq!(id.arch_family(), Some(ArchFamily::Blackwell2));
        assert_eq!(id.arch_family().unwrap().mmu_format(), MmuFormat::Ver3);
        assert!(id.arch_family().unwrap().requires_gsp());

        // GV100 A1: arch=0x14, impl=0x0
        let gv100_boot42 = (0x140_u32 << 20) | (0xa << 16) | (0x1 << 12);
        let gv = BootId::decode(0, gv100_boot42);
        assert_eq!(gv.arch_family(), Some(ArchFamily::Volta));
        assert!(gv.arch_family().unwrap().is_pre_gsp());
        assert_eq!(gv.arch_family().unwrap().mmu_format(), MmuFormat::Ver2);

        // Rubin GR100: arch=0x1c
        let gr100_boot42 = 0x1c0_u32 << 20;
        let gr = BootId::decode(0, gr100_boot42);
        assert_eq!(gr.arch_family(), Some(ArchFamily::Rubin));
        assert_eq!(gr.arch_family().unwrap().mmu_format(), MmuFormat::Ver3);
    }
}
