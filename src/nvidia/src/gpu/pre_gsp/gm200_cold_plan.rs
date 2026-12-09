// SPDX-License-Identifier: MIT
//! Inspect a GM200 ROM and validate the inputs for a cold POST without executing them.
//!
//! Parser adapted from nvdriver/nvdriver#858 (MIT, QuixiAI / Eric Hartford)
//! and its nouveau GM200 DEVINIT and ROM-table parsing sources.
//!
//! nouveau notice (MIT), reproduced as its license requires:
//!
//! Copyright 2012-2013 Red Hat Inc.
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy of this
//! software and associated documentation files (the "Software"), to deal in the Software
//! without restriction, including without limitation the rights to use, copy, modify,
//! merge, publish, distribute, sublicense, and/or sell copies of the Software, and to
//! permit persons to whom the Software is furnished to do so, subject to the following
//! conditions:
//!
//! The above copyright notice and this permission notice shall be included in all copies
//! or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED,
//! INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
//! PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE COPYRIGHT HOLDER(S) OR
//! AUTHOR(S) BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF
//! CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE
//! OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

#![forbid(unsafe_code)]

const MAX_IMAGES: u32 = 16;
pub const PROM_WINDOW: u32 = 0x10_0000;
pub const PROM_BASE: u32 = 0x0030_0000;

/// Read only the expansion headers to size the later ROM snapshot. The
/// supplied reader returns a naturally aligned PROM word, relative to PROM_BASE.
pub fn prom_extent(mut read_word: impl FnMut(u32) -> u32, mapped: u32) -> Option<u32> {
    let limit = mapped.min(PROM_WINDOW) & !3;
    let mut cached = None;
    rom_extent(
        &mut |offset| {
            if offset >= limit {
                return None;
            }
            let aligned = offset & !3;
            let word = match cached {
                Some((a, word)) if a == aligned => word,
                _ => {
                    let word = read_word(aligned);
                    cached = Some((aligned, word));
                    word
                }
            };
            Some((word >> ((offset & 3) * 8)) as u8)
        },
        limit,
    )
}

/// PMU table application types (`nvbios_pmuRm` callers).
pub const PMU_APP_PRE_OS: u8 = 0x01;
pub const PMU_APP_DEVINIT: u8 = 0x04;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    NoImage,
    NoBit,
    NoBitI,
    NoPmuApp(u8),
    OutOfBounds(u32),
    InvalidTable,
}

/// One expansion-ROM image (`struct nvbios_image`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Image {
    pub base: u32,
    pub size: u32,
    pub kind: u8,
    pub last: bool,
}

fn rd16_with<F: FnMut(u32) -> Option<u8>>(rd: &mut F, a: u32) -> Option<u16> {
    Some(u16::from_le_bytes([rd(a)?, rd(a.checked_add(1)?)?]))
}

fn rd32_with<F: FnMut(u32) -> Option<u8>>(rd: &mut F, a: u32) -> Option<u32> {
    Some(u32::from_le_bytes([
        rd(a)?,
        rd(a.checked_add(1)?)?,
        rd(a.checked_add(2)?)?,
        rd(a.checked_add(3)?)?,
    ]))
}

/// `nvbios_imagen` on raw (unremapped) addresses: ROM signature, PCIR, then NPDE for
/// anything but the NVIDIA-specific `0x70` image.
pub fn image_at<F: FnMut(u32) -> Option<u8>>(rd: &mut F, base: u32) -> Option<Image> {
    match rd16_with(rd, base)? {
        0xaa55 | 0xbb77 | 0x4e56 => {}
        _ => return None,
    }
    let ptr = rd16_with(rd, base.checked_add(0x18)?)?;
    if ptr == 0 {
        return None;
    }
    let pcir = base.checked_add(u32::from(ptr))?;
    match rd32_with(rd, pcir)? {
        0x5249_4350 | 0x5349_4752 | 0x5344_504e => {}
        _ => return None,
    }
    let hdr = u32::from(rd16_with(rd, pcir.checked_add(0x0a)?)?);
    let mut size = u32::from(rd16_with(rd, pcir.checked_add(0x10)?)?) * 512;
    let kind = rd(pcir.checked_add(0x14)?)?;
    let mut last = rd(pcir.checked_add(0x15)?)? & 0x80 != 0;
    if kind != 0x70 {
        let npde = pcir.checked_add(hdr)?.checked_add(0x0f)? & !0x0f;
        if rd32_with(rd, npde) == Some(0x4544_504e) {
            size = u32::from(rd16_with(rd, npde.checked_add(0x08)?)?) * 512;
            last = rd(npde.checked_add(0x0a)?)? & 0x80 != 0;
        }
    } else {
        last = true;
    }
    let end = base.checked_add(size)?;
    if size == 0 || pcir.checked_add(0x16)? > end {
        return None;
    }
    Some(Image {
        base,
        size,
        kind,
        last,
    })
}

/// Total length of the image chain starting at 0, as `shadow_image` fetches it.
pub fn rom_extent<F: FnMut(u32) -> Option<u8>>(rd: &mut F, limit: u32) -> Option<u32> {
    let mut base = 0u32;
    let mut n = 0u32;
    loop {
        let img = image_at(rd, base)?;
        let end = base.checked_add(img.size)?;
        if end > limit {
            return None;
        }
        base = end;
        n += 1;
        if img.last {
            return Some(base);
        }
        if n == MAX_IMAGES {
            return None;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitEntry {
    pub id: u8,
    pub version: u8,
    pub length: u16,
    pub offset: u32,
}

/// One PMU application from the BIT `'p'` table (`struct nvbios_pmuR`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PmuApp {
    pub boot_addr_pmu: u32,
    pub boot_addr: u32,
    pub boot_size: u32,
    pub code_addr_pmu: u32,
    pub code_addr: u32,
    pub code_size: u32,
    pub init_addr_pmu: u32,
    pub data_addr_pmu: u32,
    pub data_addr: u32,
    pub data_size: u32,
    pub args_addr_pmu: u32,
}

/// A shadowed VBIOS with nouveau's address remapping (`nvbios_addr`).
pub struct Rom<'a> {
    data: &'a [u8],
    pub image0_size: u32,
    pub imaged_addr: u32,
    pub bit_offset: u32,
}

impl<'a> Rom<'a> {
    pub fn new(data: &'a [u8]) -> Result<Self, Error> {
        let limit = u32::try_from(data.len()).map_err(|_| Error::NoImage)?;
        if limit > PROM_WINDOW {
            return Err(Error::NoImage);
        }
        let mut raw = |a: u32| data.get(a as usize).copied();
        let extent = rom_extent(&mut raw, limit).ok_or(Error::NoImage)?;
        let data = &data[..extent as usize];
        let mut raw = |a: u32| data.get(a as usize).copied();
        let img0 = image_at(&mut raw, 0).ok_or(Error::NoImage)?;
        let mut imaged_addr = 0;
        let mut cur = img0;
        while !cur.last {
            cur = image_at(&mut raw, cur.base + cur.size).ok_or(Error::NoImage)?;
            if cur.kind == 0xe0 && imaged_addr == 0 {
                imaged_addr = cur.base;
            } else if cur.kind == 0xe0 {
                return Err(Error::InvalidTable);
            }
        }
        let bit_offset = find_bit(&data[..img0.size as usize]);
        Ok(Self {
            data,
            image0_size: img0.size,
            imaged_addr,
            bit_offset,
        })
    }

    fn addr(&self, addr: u32, size: u32) -> Result<usize, Error> {
        let mut a = addr;
        if addr < self.image0_size
            && addr
                .checked_add(size)
                .is_none_or(|end| end > self.image0_size)
        {
            return Err(Error::OutOfBounds(addr));
        }
        if a >= self.image0_size && self.imaged_addr != 0 {
            a -= self.image0_size;
            a = a
                .checked_add(self.imaged_addr)
                .ok_or(Error::OutOfBounds(addr))?;
        }
        let end = a.checked_add(size).ok_or(Error::OutOfBounds(addr))?;
        if end as usize > self.data.len() {
            return Err(Error::OutOfBounds(addr));
        }
        Ok(a as usize)
    }

    pub fn rd08(&self, addr: u32) -> Result<u8, Error> {
        let a = self.addr(addr, 1)?;
        Ok(self.data[a])
    }

    pub fn rd16(&self, addr: u32) -> Result<u16, Error> {
        let a = self.addr(addr, 2)?;
        Ok(u16::from_le_bytes([self.data[a], self.data[a + 1]]))
    }

    pub fn rd32(&self, addr: u32) -> Result<u32, Error> {
        let a = self.addr(addr, 4)?;
        Ok(u32::from_le_bytes([
            self.data[a],
            self.data[a + 1],
            self.data[a + 2],
            self.data[a + 3],
        ]))
    }

    /// `bit_entry`.
    pub fn bit_entry(&self, id: u8) -> Result<Option<BitEntry>, Error> {
        if self.bit_offset == 0 {
            return Err(Error::NoBit);
        }
        let b = self.bit_offset;
        let entries = self.rd08(b + 10)?;
        let step = u32::from(self.rd08(b + 9)?);
        let header = u32::from(self.rd08(b + 8)?);
        if header < 12 || step < 6 {
            return Err(Error::InvalidTable);
        }
        let mut found = None;
        let mut entry = b + header;
        for _ in 0..entries {
            if self.rd08(entry)? == id {
                if found.is_some() {
                    return Err(Error::InvalidTable);
                }
                found = Some(BitEntry {
                    id,
                    version: self.rd08(entry + 1)?,
                    length: self.rd16(entry + 2)?,
                    offset: u32::from(self.rd16(entry + 4)?),
                });
            }
            entry = entry.checked_add(step).ok_or(Error::OutOfBounds(entry))?;
        }
        Ok(found)
    }

    /// `nvbios_pmuRm`.
    pub fn pmu_app(&self, kind: u8) -> Result<Option<PmuApp>, Error> {
        let Some(p) = self.bit_entry(b'p')? else {
            return Ok(None);
        };
        if p.version != 2 || p.length < 4 {
            return Ok(None);
        }
        let table = self.rd32(p.offset)?;
        if table == 0 {
            return Ok(None);
        }
        self.addr(table, 4)?;
        let hdr = u32::from(self.rd08(table + 1)?);
        let len = u32::from(self.rd08(table + 2)?);
        let cnt = u32::from(self.rd08(table + 3)?);
        if hdr < 4 || len < 6 {
            return Err(Error::InvalidTable);
        }
        let entries = table.checked_add(hdr).ok_or(Error::OutOfBounds(table))?;
        self.addr(entries, cnt * len)?;
        let mut found = None;
        for idx in 0..cnt {
            let e = entries + idx * len;
            let etype = self.rd08(e)?;
            let edata = self.rd32(e + 2)?;
            if etype != kind || edata == 0 {
                continue;
            }
            if found.is_some() {
                return Err(Error::InvalidTable);
            }
            let d = edata;
            self.addr(d, 0x30)?;
            let boot_addr = d.checked_add(0x30).ok_or(Error::OutOfBounds(d))?;
            let boot_lo = self.rd32(d + 0x18)?;
            let boot_size = self
                .rd32(d + 0x1c)?
                .checked_sub(boot_lo)
                .ok_or(Error::OutOfBounds(d))?;
            let boot_addr_pmu = self
                .rd32(d + 0x10)?
                .checked_add(boot_lo)
                .ok_or(Error::OutOfBounds(d))?;
            found = Some(PmuApp {
                init_addr_pmu: self.rd32(d + 0x08)?,
                args_addr_pmu: self.rd32(d + 0x0c)?,
                boot_addr,
                boot_addr_pmu,
                boot_size,
                code_addr: boot_addr
                    .checked_add(boot_size)
                    .ok_or(Error::OutOfBounds(d))?,
                code_addr_pmu: boot_addr_pmu
                    .checked_add(boot_size)
                    .ok_or(Error::OutOfBounds(d))?,
                code_size: self.rd32(d + 0x20)?,
                data_addr: boot_addr
                    .checked_add(self.rd32(d + 0x24)?)
                    .ok_or(Error::OutOfBounds(d))?,
                data_addr_pmu: self.rd32(d + 0x28)?,
                data_size: self.rd32(d + 0x2c)?,
            });
        }
        Ok(found)
    }
}

/// `nvbios_findstr(data, size, "\xff\xb8BIT", 5)`; 0 = not found.
fn find_bit(data: &[u8]) -> u32 {
    const SIG: [u8; 5] = [0xff, 0xb8, b'B', b'I', b'T'];
    if data.len() < SIG.len() {
        return 0;
    }
    let mut i = 0usize;
    while i + SIG.len() <= data.len() {
        if data[i] == SIG[0]
            && data[i + 1] == SIG[1]
            && data[i + 2] == SIG[2]
            && data[i + 3] == SIG[3]
            && data[i + 4] == SIG[4]
        {
            return i as u32;
        }
        i += 1;
    }
    0
}

/// Everything `gm200_devinit_post` needs, validated before any register write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub devinit: PmuApp,
    pub preos: Option<PmuApp>,
    /// BIT `'I'` +0x14/+0x16: tables used by script opcodes.
    pub tables: (u32, u32),
    /// BIT `'I'` +0x18/+0x1a: boot scripts.
    pub scripts: (u32, u32),
}

pub fn plan(rom: &Rom<'_>) -> Result<Plan, Error> {
    let i = rom.bit_entry(b'I')?.ok_or(Error::NoBitI)?;
    if i.version != 1 || i.length < 0x1c {
        return Err(Error::NoBitI);
    }
    let devinit = rom
        .pmu_app(PMU_APP_DEVINIT)?
        .ok_or(Error::NoPmuApp(PMU_APP_DEVINIT))?;
    let preos = rom.pmu_app(PMU_APP_PRE_OS)?;
    rom.addr(i.offset, u32::from(i.length))?;
    let tables = (
        u32::from(rom.rd16(i.offset + 0x14)?),
        u32::from(rom.rd16(i.offset + 0x16)?),
    );
    let scripts = (
        u32::from(rom.rd16(i.offset + 0x18)?),
        u32::from(rom.rd16(i.offset + 0x1a)?),
    );
    // Touch every byte the upload will read, so a truncated ROM fails here, not halfway
    // through a potential future PMU upload.
    preflight_app(rom, &devinit)?;
    if let Some(app) = preos.as_ref() {
        preflight_app(rom, app)?;
    }
    preflight_span(rom, tables.0, tables.1)?;
    preflight_span(rom, scripts.0, scripts.1)?;
    Ok(Plan {
        devinit,
        preos,
        tables,
        scripts,
    })
}

fn preflight_span(rom: &Rom<'_>, addr: u32, len: u32) -> Result<(), Error> {
    if len == 0 {
        return Ok(());
    }
    let rounded = len.checked_add(3).ok_or(Error::OutOfBounds(addr))? & !3;
    rom.addr(addr, rounded)?;
    Ok(())
}

/// The boot, code and data payloads of a PMU application.
fn preflight_app(rom: &Rom<'_>, app: &PmuApp) -> Result<(), Error> {
    preflight_span(rom, app.boot_addr, app.boot_size)?;
    preflight_span(rom, app.code_addr, app.code_size)?;
    preflight_span(rom, app.data_addr, app.data_size)
}

#[cfg(test)]
#[path = "gm200_cold_plan_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "gm200_cold_replay.rs"]
mod cold_replay;
