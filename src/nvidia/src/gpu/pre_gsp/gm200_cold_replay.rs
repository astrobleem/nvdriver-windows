// SPDX-License-Identifier: MIT
//! Offline GM200 DEVINIT transaction model; not linked into the Windows driver.
//! Based on nvdriver/nvdriver#858 and nouveau nvkm/falcon/base.c.
//! No reset, register I/O, firmware execution, PRE_OS or POST-bit mutation here.

use super::{plan, Rom};
extern crate std;
use std::vec::Vec;

const BLOCK: u32 = 256;
// Simulated read budget, not a Windows scheduling policy. Linux polls every 100 us.
const SCRUB_POLLS: usize = 100;
const DONE_POLLS: usize = 20_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Rom(super::Error),
    Capacity,
    Layout,
    ScrubTimeout,
    DevinitTimeout,
}

impl From<super::Error> for Failure {
    fn from(value: super::Error) -> Self {
        Self::Rom(value)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Reset,
    Imem {
        addr: u32,
        secure: bool,
        tag: u32,
        words: Vec<u32>,
    },
    Dmem {
        addr: u32,
        words: Vec<u32>,
    },
    Start(u32),
}

fn check(addr: u32, bytes: u32, align: u32, cap: u32) -> Result<(), Failure> {
    if addr % align != 0 || bytes == 0 {
        return Err(Failure::Layout);
    }
    if addr.checked_add(bytes).is_none_or(|end| end > cap) {
        return Err(Failure::Capacity);
    }
    Ok(())
}

fn round(bytes: u32, align: u32) -> Result<u32, Failure> {
    Ok(bytes.checked_add(align - 1).ok_or(Failure::Capacity)? & !(align - 1))
}

fn data_action(rom: &Rom<'_>, src: u32, bytes: u32, dst: u32, cap: u32) -> Result<Action, Failure> {
    let bytes = round(bytes, 4)?;
    check(dst, bytes, 4, cap)?;
    let words = (0..bytes)
        .step_by(4)
        .map(|off| rom.rd32(src + off))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Action::Dmem { addr: dst, words })
}

fn prepare(rom: &Rom<'_>, hwcfg: u32, hwcfg1: u32) -> Result<Vec<Action>, Failure> {
    // Falcon HWCFG encodes both memory sizes in 256-byte blocks (nvkm_falcon_oneinit).
    let imem = (hwcfg & 0x1ff) << 8;
    let dmem = (hwcfg & 0x3fe00) >> 1;
    let imem_ports = (hwcfg1 >> 8) & 0xf;
    let dmem_ports = (hwcfg1 >> 12) & 0xf;
    let secret = (hwcfg1 >> 4) & 3;
    if hwcfg == u32::MAX
        || hwcfg1 == u32::MAX
        || imem == 0
        || dmem == 0
        || imem_ports == 0
        || dmem_ports == 0
        || secret == 0
    {
        return Err(Failure::Capacity);
    }
    let p = plan(rom)?;
    let a = p.devinit;
    let mut actions = Vec::new();
    for (src, dst, len, secure) in [
        (a.boot_addr, a.boot_addr_pmu, a.boot_size, false),
        (a.code_addr, a.code_addr_pmu, a.code_size, true),
    ] {
        let written = round(len, BLOCK)?;
        check(dst, written, BLOCK, imem)?;
        let source_words = round(len, 4)? / 4;
        for page in (0..written).step_by(BLOCK as usize) {
            let addr = dst + page;
            let words = (0..BLOCK / 4)
                .map(|i| {
                    let word = page / 4 + i;
                    if word < source_words {
                        rom.rd32(src + word * 4)
                    } else {
                        Ok(0)
                    }
                })
                .collect::<Result<Vec<_>, _>>()?;
            actions.push(Action::Imem {
                addr,
                secure,
                tag: addr / BLOCK,
                words,
            });
        }
    }

    // The current scratch model only accepts boot vectors within the actual payload.
    let entry = a.init_addr_pmu;
    if ![
        (a.boot_addr_pmu, a.boot_size),
        (a.code_addr_pmu, a.code_size),
    ]
    .iter()
    .any(|&(start, len)| entry.checked_sub(start).is_some_and(|off| off < len))
    {
        return Err(Failure::Layout);
    }

    let app_data = data_action(rom, a.data_addr, a.data_size, a.data_addr_pmu, dmem)?;
    let Action::Dmem { addr, ref words } = app_data else {
        unreachable!()
    };
    // Resolve the ROM-provided DMEM pointer chain from the exact data planned for upload.
    // Uninitialized backing memory must never become a source of destination pointers.
    let read_arg = |pmu: u32| {
        let off = pmu
            .checked_sub(addr)
            .filter(|off| off % 4 == 0)
            .ok_or(Failure::Layout)?;
        if off.checked_add(4).is_none_or(|end| end > a.data_size) {
            return Err(Failure::Layout);
        }
        words.get(off as usize / 4).copied().ok_or(Failure::Layout)
    };
    let base = read_arg(a.args_addr_pmu.checked_add(8).ok_or(Failure::Layout)?)?;
    let table = read_arg(base.checked_add(8).ok_or(Failure::Layout)?)?;
    let script = read_arg(base.checked_add(16).ok_or(Failure::Layout)?)?;
    let table_end = table
        .checked_add(round(p.tables.1, 4)?)
        .ok_or(Failure::Capacity)?;
    let script_end = script
        .checked_add(round(p.scripts.1, 4)?)
        .ok_or(Failure::Capacity)?;
    // Do not let the first upload alter the pointer chain the original sequence
    // would use for the second. Overlaid data is outside this model's scope.
    let data_end = addr + round(a.data_size, 4)?;
    if (table < script_end && script < table_end)
        || (table < data_end && addr < table_end)
        || (script < data_end && addr < script_end)
    {
        return Err(Failure::Layout);
    }
    actions.push(app_data);
    actions.push(data_action(rom, p.tables.0, p.tables.1, table, dmem)?);
    actions.push(data_action(rom, p.scripts.0, p.scripts.1, script, dmem)?);
    actions.push(Action::Start(entry));
    Ok(actions)
}

/// Apply the action list only after complete preflight. The two poll callbacks stand
/// in for scrub completion and DEVINIT completion; neither may proceed forever.
fn replay(
    rom: &Rom<'_>,
    hwcfg: u32,
    hwcfg1: u32,
    mut observe: impl FnMut(Action),
    mut scrub: impl FnMut() -> bool,
    mut done: impl FnMut() -> bool,
) -> Result<(), Failure> {
    let actions = prepare(rom, hwcfg, hwcfg1)?;
    observe(Action::Reset);
    if !(0..SCRUB_POLLS).any(|_| scrub()) {
        return Err(Failure::ScrubTimeout);
    }
    for action in actions {
        observe(action);
    }
    if !(0..DONE_POLLS).any(|_| done()) {
        return Err(Failure::DevinitTimeout);
    }
    Ok(())
}

#[cfg(test)]
#[path = "gm200_cold_replay_tests.rs"]
mod tests;
