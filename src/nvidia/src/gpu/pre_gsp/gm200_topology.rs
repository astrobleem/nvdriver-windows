// SPDX-License-Identifier: MIT
//! Read-only graphics/copy runlist discovery for the Tesla M40 (GM200).
//!
//! PTOP layout adapted from nvdriver/nvdriver#858 (MIT; Copyright 2026
//! QuixiAI / Eric Hartford). This does not start or reset either engine.
#![forbid(unsafe_code)]

use crate::gpu::{chip_arch::ArchFamily, ProbedIdentity};
use nv_win_abi::NvStatus;

const PTOP: u32 = 0x0002_2700;
const ENTRIES: u32 = 64;
const CHAIN: u32 = 1 << 31;

#[derive(Debug, PartialEq, Eq)]
pub struct M40Topology {
    pub graphics: u8,
    pub copy: [u8; 3],
}

/// Discover, rather than assume, the four runlists needed for the first
/// compute smoke test. Never program MMIO from this path.
pub fn read_m40(
    identity: ProbedIdentity,
    mut read32: impl FnMut(u32) -> u32,
) -> Result<M40Topology, NvStatus> {
    if identity.arch_family != ArchFamily::Maxwell2 || identity.boot_id.chip_id != 0x120 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let mut runlists = [None; 4]; // GR, CE0, CE1, CE2
    let (mut engine, mut runlist, mut pending) = (None, None, false);
    for index in 0..ENTRIES {
        let word = read32(PTOP + index * 4);
        if word == u32::MAX || (word >> 20) == 0xbad {
            return Err(NvStatus::INVALID_DATA);
        }
        if word & 3 == 0 {
            if pending {
                return Err(NvStatus::INVALID_DATA);
            }
            continue;
        }
        match word & 3 {
            2 if word & 0x10 != 0 => {
                if runlist.replace(((word >> 21) & 0xf) as u8).is_some() {
                    return Err(NvStatus::INVALID_DATA);
                }
            }
            3 => {
                if engine.replace((word >> 2) & 0x1fff_ffff).is_some() {
                    return Err(NvStatus::INVALID_DATA);
                }
            }
            _ => {}
        }
        pending = word & CHAIN != 0;
        if pending {
            continue;
        }
        if let (Some(engine), Some(runlist)) = (engine.take(), runlist.take()) {
            if let Some(slot) = runlists.get_mut(engine as usize) {
                match slot.replace(runlist) {
                    Some(old) if old != runlist => return Err(NvStatus::INVALID_DATA),
                    _ => {}
                }
            }
        }
    }
    if pending {
        return Err(NvStatus::INVALID_DATA);
    }
    let [Some(graphics), Some(ce0), Some(ce1), Some(ce2)] = runlists else {
        return Err(NvStatus::INVALID_DATA);
    };
    Ok(M40Topology {
        graphics,
        copy: [ce0, ce1, ce2],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::chip_arch::BootId;
    use crate::gpu::gsp_boot::DEFAULT_GSP_ABI;

    fn identity(chip: u32, arch_family: ArchFamily) -> ProbedIdentity {
        let boot42 = chip << 20;
        ProbedIdentity {
            boot0: 0,
            boot42,
            boot_id: BootId::decode(0, boot42),
            arch_family,
            gsp_abi: DEFAULT_GSP_ABI,
            gsp_firmware: None,
        }
    }

    fn fixture() -> [u32; 64] {
        let mut words = [0; 64];
        // Topology observed on the M40 in the Linux work. Encode fields,
        // not a canned set of expected read32 return values by offset.
        for (i, runlist) in [0u32, 4, 5, 0].into_iter().enumerate() {
            words[3 * i] = CHAIN | 1;
            words[3 * i + 1] = CHAIN | (runlist << 21) | 0x12;
            words[3 * i + 2] = ((i as u32) << 2) | 3;
        }
        words
    }

    #[test]
    fn finds_graphics_and_copy_runlists_with_a_bounded_read() {
        let mut reads = 0;
        let words = fixture();
        let m40 = identity(0x120, ArchFamily::Maxwell2);
        assert!(!m40.supports_windows_live_gsp());
        let found = read_m40(m40, |offset| {
            assert_eq!(offset, PTOP + reads * 4);
            reads += 1;
            words[((offset - PTOP) / 4) as usize]
        });
        assert_eq!(reads, ENTRIES);
        assert_eq!(
            found,
            Ok(M40Topology {
                graphics: 0,
                copy: [4, 5, 0]
            })
        );
    }

    #[test]
    fn wrong_die_never_touches_mmio() {
        assert_eq!(
            read_m40(identity(0x124, ArchFamily::Maxwell2), |_| panic!(
                "unexpected read"
            )),
            Err(NvStatus::NOT_SUPPORTED),
        );
    }

    #[test]
    fn rejects_unreadable_incomplete_or_conflicting_topology() {
        let m40 = identity(0x120, ArchFamily::Maxwell2);
        assert_eq!(read_m40(m40, |_| u32::MAX), Err(NvStatus::INVALID_DATA));
        assert_eq!(read_m40(m40, |_| 0xbad0_0100), Err(NvStatus::INVALID_DATA));
        assert_eq!(read_m40(m40, |_| 0), Err(NvStatus::INVALID_DATA));
        let mut words = fixture();
        words[12..15].copy_from_slice(&[CHAIN | 1, CHAIN | (7 << 21) | 0x12, 3]);
        let result = read_m40(m40, |offset| words[((offset - PTOP) / 4) as usize]);
        assert_eq!(result, Err(NvStatus::INVALID_DATA));
        words = fixture();
        words[63] = CHAIN | 1;
        let result = read_m40(m40, |offset| words[((offset - PTOP) / 4) as usize]);
        assert_eq!(result, Err(NvStatus::INVALID_DATA));
    }
}
