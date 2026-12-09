// SPDX-License-Identifier: MIT
// Synthetic fixtures adapted from nvdriver/nvdriver#858.
extern crate std;
use super::*;
use std::vec;
use std::vec::Vec;

pub(super) fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
pub(super) fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// One PCI expansion image at `base` with a PCIR at +0x40 (no NPDE).
fn image(b: &mut [u8], base: usize, size_512: u16, kind: u8, last: bool) {
    put16(b, base, 0xaa55);
    put16(b, base + 0x18, 0x40);
    let p = base + 0x40;
    put32(b, p, 0x5249_4350);
    put16(b, p + 0x0a, 0x18);
    put16(b, p + 0x10, size_512);
    b[p + 0x14] = kind;
    b[p + 0x15] = if last { 0x80 } else { 0 };
}

/// A 2-image ROM: image 0 (legacy, 0x2000 bytes) holds BIT; image 1 is type 0xe0 and holds
/// the `'I'` data, PMU table and app, reached through the `imaged_addr` remap.
pub(super) fn synthetic_rom() -> Vec<u8> {
    let mut b = vec![0u8; 0x4000];
    image(&mut b, 0, 0x10, 0x00, false);
    image(&mut b, 0x2000, 0x10, 0xe0, true);
    // BIT header at 0x100: hdr 12, token size 6, 2 tokens.
    let bit = 0x100;
    b[bit..bit + 5].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T']);
    b[bit + 8] = 12;
    b[bit + 9] = 6;
    b[bit + 10] = 2;
    // Token 'I' v1, len 0x1c, offset 0x200 (in image 0).
    let t = bit + 12;
    b[t] = b'I';
    b[t + 1] = 1;
    put16(&mut b, t + 2, 0x1c);
    put16(&mut b, t + 4, 0x200);
    // Token 'p' v2, len 4, offset 0x220.
    let t = t + 6;
    b[t] = b'p';
    b[t + 1] = 2;
    put16(&mut b, t + 2, 4);
    put16(&mut b, t + 4, 0x220);
    // 'I' data: tables at logical 0x2400 len 8, scripts at 0x2410 len 4.
    put16(&mut b, 0x200 + 0x14, 0x2400);
    put16(&mut b, 0x200 + 0x16, 8);
    put16(&mut b, 0x200 + 0x18, 0x2410);
    put16(&mut b, 0x200 + 0x1a, 4);
    // 'p' -> PMU table pointer, logical 0x2100 (image 1 at physical 0x2000 + 0x100).
    put32(&mut b, 0x220, 0x2100);
    // PMU table (physical 0x2100): ver 1, hdr 4, len 6, cnt 2.
    let pt = 0x2000 + 0x100;
    b[pt..pt + 4].copy_from_slice(&[1, 4, 6, 2]);
    // Entry 0: type 1 (PRE_OS) -> 0x2300; entry 1: type 4 (DEVINIT) -> 0x2200.
    b[pt + 4] = PMU_APP_PRE_OS;
    put32(&mut b, pt + 4 + 2, 0x2300);
    b[pt + 10] = PMU_APP_DEVINIT;
    put32(&mut b, pt + 10 + 2, 0x2200);
    // DEVINIT app header (logical 0x2200 -> physical 0x2200).
    let a = 0x2200;
    put32(&mut b, a + 0x08, 0x40); // init_addr_pmu
    put32(&mut b, a + 0x0c, 0x800); // args_addr_pmu
    put32(&mut b, a + 0x10, 0x0); // boot base pmu
    put32(&mut b, a + 0x18, 0x0); // boot lo
    put32(&mut b, a + 0x1c, 0x8); // boot hi -> boot_size 8
    put32(&mut b, a + 0x20, 0x8); // code_size
    put32(&mut b, a + 0x24, 0x10); // data offset
    put32(&mut b, a + 0x28, 0x400); // data_addr_pmu
    put32(&mut b, a + 0x2c, 0x4); // data_size
    put32(&mut b, a + 0x30, 0xb00710); // boot word 0
    put32(&mut b, a + 0x38, 0xc0de0001); // code word 0
    put32(&mut b, a + 0x40, 0xda7a0001); // data word 0
                                         // PRE_OS app header.
    let a = 0x2300;
    put32(&mut b, a + 0x08, 0x80);
    put32(&mut b, a + 0x1c, 0x4);
    put32(&mut b, a + 0x20, 0x4);
    put32(&mut b, a + 0x24, 0x8);
    put32(&mut b, a + 0x2c, 0x4);
    // tables + scripts payload
    put32(&mut b, 0x2400, 0x7ab1e000);
    put32(&mut b, 0x2404, 0x7ab1e001);
    put32(&mut b, 0x2410, 0x5c417000);
    b
}

#[test]
fn image_walk_and_extent() {
    let b = synthetic_rom();
    let mut rd = |a: u32| b.get(a as usize).copied();
    let i0 = image_at(&mut rd, 0).unwrap();
    assert_eq!((i0.size, i0.kind, i0.last), (0x2000, 0, false));
    assert_eq!(rom_extent(&mut rd, PROM_WINDOW), Some(0x4000));
    assert_eq!(rom_extent(&mut rd, 0x3000), None);
}

#[test]
fn remap_bit_and_pmu_table() {
    let b = synthetic_rom();
    let rom = Rom::new(&b).unwrap();
    assert_eq!(rom.image0_size, 0x2000);
    assert_eq!(rom.imaged_addr, 0x2000);
    assert_eq!(rom.bit_offset, 0x100);
    let p = plan(&rom).unwrap();
    let d = p.devinit;
    assert_eq!(d.init_addr_pmu, 0x40);
    assert_eq!(d.args_addr_pmu, 0x800);
    assert_eq!((d.boot_addr, d.boot_size, d.boot_addr_pmu), (0x2230, 8, 0));
    assert_eq!((d.code_addr, d.code_size, d.code_addr_pmu), (0x2238, 8, 8));
    assert_eq!(
        (d.data_addr, d.data_size, d.data_addr_pmu),
        (0x2240, 4, 0x400)
    );
    assert_eq!(p.tables, (0x2400, 8));
    assert_eq!(p.scripts, (0x2410, 4));
    assert!(p.preos.is_some());
}

/// `synthetic_rom` with a 4 KiB type-3 image inserted before the 0xe0 image: the logical
/// addresses stay the same, but image 1 now starts at physical 0x3000, so the parser only
/// finds the payloads through a non-identity `Rom::addr` remap.
#[test]
fn remap_moves_payloads_behind_an_inserted_image() {
    let base = synthetic_rom();
    let mut b = vec![0u8; 0x5000];
    b[..0x2000].copy_from_slice(&base[..0x2000]);
    image(&mut b, 0x2000, 0x08, 0x03, false);
    b[0x3000..].copy_from_slice(&base[0x2000..]);
    let rom = Rom::new(&b).unwrap();
    assert_eq!(rom.image0_size, 0x2000);
    assert_eq!(rom.imaged_addr, 0x3000);
    let p = plan(&rom).unwrap();
    assert_eq!(p.devinit.init_addr_pmu, 0x40);
    assert_eq!(p.tables, (0x2400, 8));
    // Logical 0x2400 is physical 0x3400 (the inserted image holds zeros there).
    assert_eq!(rom.rd32(0x2400).unwrap(), 0x7ab1_e000);
    assert_eq!(rom.rd32(p.devinit.code_addr).unwrap(), 0xc0de_0001);
    assert_eq!(u32::from_le_bytes(b[0x2400..0x2404].try_into().unwrap()), 0);
}

#[test]
fn truncated_rom_fails_before_any_write() {
    let mut b = synthetic_rom();
    // Make the DEVINIT code size run past the end of the ROM.
    put32(&mut b, 0x2200 + 0x20, 0x10000);
    let rom = Rom::new(&b).unwrap();
    assert!(matches!(plan(&rom), Err(Error::OutOfBounds(_))));
}

#[test]
fn missing_devinit_app() {
    let mut b = synthetic_rom();
    b[0x2100 + 10] = 0x09;
    let rom = Rom::new(&b).unwrap();
    assert_eq!(plan(&rom), Err(Error::NoPmuApp(PMU_APP_DEVINIT)));
}

#[test]
fn rejects_rom_padding_as_firmware_and_does_not_wrap_image_chain() {
    let mut b = synthetic_rom();
    let rom = Rom::new(&b[..0x3fff]);
    assert!(matches!(rom, Err(Error::NoImage)));
    b.resize(0x4200, 0xa5);
    let rom = Rom::new(&b).unwrap();
    assert_eq!(rom.rd08(0x4000), Err(Error::OutOfBounds(0x4000)));
    assert_eq!(rom.rd32(0x1ffe), Err(Error::OutOfBounds(0x1ffe)));
    b[0x2055] = 0;
    assert!(matches!(Rom::new(&b), Err(Error::NoImage)));
}

#[test]
fn rejects_zero_stride_and_duplicate_devinit_entries() {
    let mut b = synthetic_rom();
    b[0x2102] = 0;
    assert_eq!(plan(&Rom::new(&b).unwrap()), Err(Error::InvalidTable));
    b[0x2102] = 6;
    b[0x2104] = PMU_APP_DEVINIT;
    assert_eq!(plan(&Rom::new(&b).unwrap()), Err(Error::InvalidTable));
}

#[test]
fn rejects_unaddressable_pmu_code_and_rounded_tail_reads() {
    let mut b = synthetic_rom();
    put32(&mut b, 0x2210, u32::MAX);
    assert!(matches!(
        plan(&Rom::new(&b).unwrap()),
        Err(Error::OutOfBounds(_))
    ));
    let mut b = synthetic_rom();
    put16(&mut b, 0x218, 0x3fff);
    put16(&mut b, 0x21a, 1);
    assert!(matches!(
        plan(&Rom::new(&b).unwrap()),
        Err(Error::OutOfBounds(_))
    ));
}

#[test]
fn prom_reads_remain_inside_the_reported_window() {
    let bytes = synthetic_rom();
    let mut count = 0;
    let extent = prom_extent(
        |offset| {
            assert_eq!(offset & 3, 0);
            let index = offset as usize;
            assert!(index + 4 <= bytes.len());
            count += 1;
            u32::from_le_bytes(bytes[index..index + 4].try_into().unwrap())
        },
        bytes.len() as u32,
    );
    assert_eq!(extent, Some(0x4000));
    assert!(count < 32);
    assert_eq!(prom_extent(|_| panic!("unmapped read"), 3), None);
    assert_eq!(prom_extent(|_| u32::MAX, 0x4000), None);
}
