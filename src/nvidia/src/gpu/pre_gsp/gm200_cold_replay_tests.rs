// SPDX-License-Identifier: MIT
use super::super::tests::{put16, put32, synthetic_rom};
use super::*;
use core::cell::Cell;

const HWCFG: u32 = 2 | 7 << 9; // 512 bytes instruction, 1792 bytes data.
const HWCFG1: u32 = 0x1110; // One port each, nonzero Falcon security capability.
const APP: usize = 0x2200;
const DATA: usize = 0x2330;

fn test_rom() -> Vec<u8> {
    let mut b = synthetic_rom();
    // Replace the old parser fixture's tiny unaligned boot data. Pack a full boot
    // page, five code bytes, then the DMEM data and its pointer table.
    put32(&mut b, APP + 8, 0x100);
    put32(&mut b, APP + 0x0c, 0x400);
    put32(&mut b, APP + 0x1c, 0x100);
    put32(&mut b, APP + 0x20, 5);
    put32(&mut b, APP + 0x24, 0x140);
    put32(&mut b, APP + 0x2c, 0x40);
    // Move the original PRE_OS record out of the expanded DEVINIT payload.
    put32(&mut b, 0x2106, 0x2500);
    b.copy_within(0x2300..0x2340, 0x2500);
    put32(&mut b, DATA, 0xc0de_0001);
    put32(&mut b, DATA + 4, 0x0000_00aa);
    put32(&mut b, 0x2370 + 8, 0x420);
    put32(&mut b, 0x2370 + 0x28, 0x500);
    put32(&mut b, 0x2370 + 0x30, 0x6fc);
    b
}

#[test]
fn replays_valid_plan_in_order_with_tags_padding_and_both_destinations() {
    let bytes = test_rom();
    let rom = Rom::new(&bytes).unwrap();
    let mut output = Vec::new();
    let scrub_count = Cell::new(0);
    let done_count = Cell::new(0);
    let after = |c: &Cell<usize>, limit| {
        c.set(c.get() + 1);
        c.get() == limit
    };
    replay(
        &rom,
        HWCFG,
        HWCFG1,
        |a| output.push(a),
        || after(&scrub_count, SCRUB_POLLS),
        || after(&done_count, DONE_POLLS),
    )
    .unwrap();
    assert_eq!(scrub_count.get(), SCRUB_POLLS);
    assert_eq!(done_count.get(), DONE_POLLS);
    assert_eq!(output.len(), 7);
    assert_eq!(output[0], Action::Reset);
    assert!(
        matches!(&output[1], Action::Imem {addr: 0, secure: false, tag: 0, words}
        if words.len() == 64 && words[0] == 0x00b0_0710)
    );
    assert!(
        matches!(&output[2], Action::Imem {addr: 0x100, secure: true, tag: 1, words}
        if words.len() == 64 && words[..2] == [0xc0de_0001, 0xaa]
          && words[2..].iter().all(|&w| w == 0))
    );
    assert!(matches!(&output[3], Action::Dmem {addr: 0x400, words} if words.len() == 16));
    assert_eq!(
        output[4],
        Action::Dmem {
            addr: 0x500,
            words: std::vec![0x7ab1_e000, 0x7ab1_e001]
        }
    );
    assert_eq!(
        output[5],
        Action::Dmem {
            addr: 0x6fc,
            words: std::vec![0x5c41_7000]
        }
    );
    assert_eq!(output[6], Action::Start(0x100));
}

#[test]
fn bad_capacity_missing_ports_or_no_secure_memory_never_reset() {
    let bytes = test_rom();
    let rom = Rom::new(&bytes).unwrap();
    for (cfg, cfg1) in [
        (0, HWCFG1),
        (HWCFG, u32::MAX),
        (u32::MAX, HWCFG1),
        (HWCFG, 0x1100),
        (HWCFG, 0x1010),
        (HWCFG, 0x0110),
        (HWCFG - 1, HWCFG1),
        (HWCFG - 512, HWCFG1),
    ] {
        assert_eq!(
            replay(
                &rom,
                cfg,
                cfg1,
                |_| panic!("action"),
                || panic!("scrub"),
                || panic!("done")
            ),
            Err(Failure::Capacity)
        );
    }
}

#[test]
fn rejects_missing_overlapping_unaligned_and_wrapping_destinations_before_reset() {
    for (at, word, expected) in [
        (APP + 0xc, u32::MAX, Failure::Layout),
        (APP + 8, 0x105, Failure::Layout),
        (APP + 0x1c, 0xfc, Failure::Layout),
        (0x2378, 0x3f4, Failure::Layout),
        (0x2378, u32::MAX - 7, Failure::Layout),
        (0x2398, 0x421, Failure::Layout),
        (0x2398, 0x400, Failure::Layout),
        (0x2398, 0x6fc, Failure::Layout),
        (0x2398, 0x700, Failure::Capacity),
        (0x2398, u32::MAX - 3, Failure::Capacity),
    ] {
        let mut b = test_rom();
        put32(&mut b, at, word);
        let rom = Rom::new(&b).unwrap();
        assert_eq!(
            replay(
                &rom,
                HWCFG,
                HWCFG1,
                |_| panic!("action"),
                || panic!("scrub"),
                || panic!("done")
            ),
            Err(expected),
            "field {at:#x}, word {word:#x}"
        );
    }
    let mut bytes = test_rom();
    put16(&mut bytes, 0x218, 0x3fff);
    let rom = Rom::new(&bytes).unwrap();
    assert!(matches!(
        replay(
            &rom,
            HWCFG,
            HWCFG1,
            |_| panic!("action"),
            || panic!("scrub"),
            || panic!("done")
        ),
        Err(Failure::Rom(_))
    ));
}

#[test]
fn scrub_timeout_never_uploads_and_devinit_timeout_never_reports_success() {
    let b = test_rom();
    let rom = Rom::new(&b).unwrap();
    let mut output = Vec::new();
    let mut polls = 0;
    assert_eq!(
        replay(
            &rom,
            HWCFG,
            HWCFG1,
            |a| output.push(a),
            || {
                polls += 1;
                false
            },
            || panic!("startup poll before scrub")
        ),
        Err(Failure::ScrubTimeout)
    );
    assert_eq!(output, [Action::Reset]);
    assert_eq!(polls, SCRUB_POLLS);
    output.clear();
    polls = 0;
    assert_eq!(
        replay(
            &rom,
            HWCFG,
            HWCFG1,
            |a| output.push(a),
            || true,
            || {
                polls += 1;
                false
            }
        ),
        Err(Failure::DevinitTimeout)
    );
    assert_eq!(output.last(), Some(&Action::Start(0x100)));
    assert_eq!(polls, DONE_POLLS);
}
