//! Bounded GM200 expansion-ROM and Devinit metadata inspection.
//! Independent of the shared Pascal/Volta parser and of live startup admission.
#![forbid(unsafe_code)]

use nv_win_abi::NvStatus;

/// Metadata from a nonempty BIOS Information Table directory token.
/// No table payload is read or retained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitTokenInfo {
    pub version: u8,
    pub data_length: u16,
    pub logical_offset: u16,
    pub rom_offset: usize,
}

/// Parsed VBIOS PCI Expansion ROM / BIT summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosRomInfo {
    pub image0_len: usize,
    pub uefi_skip: usize,
    pub bit_header_offset: Option<usize>,
    pub init_table: Option<BitTokenInfo>,
    pub falcon_data_table: Option<BitTokenInfo>,
    /// Nonempty Falcon Data directory entry, not evidence of a DEVINIT application or POST.
    pub has_devinit_token: bool,
}

// Read only image-directory metadata. Actual firmware applications and data
// tables are intentionally outside this parser's contract.
// Format references: NVIDIA BIOS Information Table Specification (v1.00);
// Linux v6.12 Nouveau bios/{base,image,pcir,npde}.c for NVIDIA image extensions.
fn le16(bytes: &[u8], offset: usize) -> Option<u16> {
    let pair = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([pair[0], pair[1]]))
}

#[derive(Clone, Copy)]
struct ImageInfo {
    end: usize,
    code_type: u8,
    last: bool,
}

fn image_info(rom: &[u8], start: usize) -> Option<ImageInfo> {
    let signature = rom.get(start..start.checked_add(2)?)?;
    // The initial PCI image is standard; subsequent NVIDIA images may use
    // the alternative ROM signatures described by Nouveau's image parser.
    if signature != [0x55, 0xaa]
        && (start == 0 || (signature != [0x77, 0xbb] && signature != b"VN"))
    {
        return None;
    }
    let pcir_rel = usize::from(le16(rom, start.checked_add(0x18)?)?);
    if pcir_rel < 0x1a {
        return None;
    }
    let pcir = start.checked_add(pcir_rel)?;
    let header = rom.get(pcir..pcir.checked_add(0x16)?)?;
    let sig = &header[..4];
    if sig != b"PCIR" && (start == 0 || (sig != b"RGIS" && sig != b"NPDS")) {
        return None;
    }
    let header_len = usize::from(le16(header, 0x0a)?);
    if header_len < 0x16 {
        return None;
    }
    let header_end = pcir.checked_add(header_len)?;
    let mut image_len = usize::from(le16(header, 0x10)?).checked_mul(512)?;
    let code_type = header[0x14];
    let mut last = header[0x15] & 0x80 != 0;
    // NVIDIA images can have an aligned NPDE extension carrying the
    // authoritative extent and last-image flag. Merely inspect that header.
    let npde = header_end.checked_add(15)? & !15;
    let mut npde_end = header_end;
    if code_type != 0x70 && rom.get(npde..npde.checked_add(4)?) == Some(b"NPDE") {
        let ext = rom.get(npde..npde.checked_add(0x0b)?)?;
        image_len = usize::from(le16(ext, 8)?).checked_mul(512)?;
        last = ext[0x0a] & 0x80 != 0;
        npde_end = npde.checked_add(0x0b)?;
    } else if code_type == 0x70 {
        last = true;
    }
    let end = start.checked_add(image_len)?;
    if image_len == 0 || end > rom.len() || header_end > end || npde_end > end {
        return None;
    }
    Some(ImageInfo {
        end,
        code_type,
        last,
    })
}

#[derive(Clone, Copy)]
struct RomLayout {
    first_end: usize,
    data_base: usize,
    chain_end: usize,
    uefi_skip: usize,
}

impl RomLayout {
    fn resolve_span(self, logical: usize, length: usize) -> Result<usize, NvStatus> {
        let invalid = NvStatus::INVALID_ARGUMENT;
        let (offset, limit) = if logical < self.first_end {
            (logical, self.first_end)
        } else {
            (
                self.data_base
                    .checked_add(logical - self.first_end)
                    .ok_or(invalid)?,
                self.chain_end,
            )
        };
        if length == 0 || offset.checked_add(length).is_none_or(|end| end > limit) {
            return Err(invalid);
        }
        Ok(offset)
    }
}

fn bit_directory(
    rom: &[u8],
    layout: RomLayout,
    bit: usize,
) -> Result<(Option<BitTokenInfo>, Option<BitTokenInfo>), NvStatus> {
    let invalid = NvStatus::INVALID_ARGUMENT;
    let first = &rom[..layout.first_end];
    let minimum_header = first
        .get(bit..bit.checked_add(12).ok_or(invalid)?)
        .ok_or(invalid)?;
    if le16(minimum_header, 6) != Some(0x0100) {
        return Err(invalid);
    }
    let header_size = usize::from(minimum_header[8]);
    let token_size = usize::from(minimum_header[9]);
    let token_count = usize::from(minimum_header[10]);
    if header_size < 12 || token_size < 6 {
        return Err(invalid);
    }
    let header_end = bit.checked_add(header_size).ok_or(invalid)?;
    let header = first.get(bit..header_end).ok_or(invalid)?;
    if header.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)) != 0 {
        return Err(invalid);
    }
    let table_size = token_size.checked_mul(token_count).ok_or(invalid)?;
    let table_end = header_end.checked_add(table_size).ok_or(invalid)?;
    let table = first.get(header_end..table_end).ok_or(invalid)?;
    let mut init = None;
    let mut falcon = None;
    for entry in table.chunks_exact(token_size) {
        let target = match entry[0] {
            b'I' => &mut init,
            b'p' => &mut falcon,
            _ => continue,
        };
        let data_length = le16(entry, 2).ok_or(invalid)?;
        let logical_offset = le16(entry, 4).ok_or(invalid)?;
        // Per the published BIT specification, a null pointer is a no-op.
        if logical_offset == 0 {
            continue;
        }
        if data_length == 0 || target.is_some() {
            return Err(invalid);
        }
        let offset = layout.resolve_span(usize::from(logical_offset), usize::from(data_length))?;
        *target = Some(BitTokenInfo {
            version: entry[1],
            data_length,
            logical_offset,
            rom_offset: offset,
        });
    }
    Ok((init, falcon))
}

fn rom_layout(rom: &[u8]) -> Result<RomLayout, NvStatus> {
    let invalid = NvStatus::INVALID_ARGUMENT;
    let first = image_info(rom, 0).ok_or(invalid)?;
    if first.code_type != 0 {
        return Err(invalid);
    }
    let image0_len = first.end;
    let mut image = first;
    let mut uefi_skip = 0usize;
    let mut immediate_efi_end = image0_len;
    let mut first_data_image = None;
    while !image.last {
        let start = image.end;
        image = image_info(rom, start).ok_or(invalid)?;
        if image.code_type == 3 {
            uefi_skip = uefi_skip.checked_add(image.end - start).ok_or(invalid)?;
            if start == immediate_efi_end {
                immediate_efi_end = image.end;
            }
        } else if image.code_type == 0xe0 && first_data_image.is_none() {
            first_data_image = Some(start);
        }
    }
    Ok(RomLayout {
        first_end: image0_len,
        data_base: first_data_image.unwrap_or(immediate_efi_end),
        chain_end: image.end,
        uefi_skip,
    })
}

fn parse_vbios_directory(rom: &[u8], layout: RomLayout) -> Result<VbiosRomInfo, NvStatus> {
    let invalid = NvStatus::INVALID_ARGUMENT;
    let image0_len = layout.first_end;
    let mut bit_header_offset = None;
    let mut init_table = None;
    let mut falcon_data_table = None;
    let mut saw_signature = false;
    for (offset, candidate) in rom[..image0_len].windows(6).enumerate() {
        if candidate != [0xff, 0xb8, b'B', b'I', b'T', 0] {
            continue;
        }
        saw_signature = true;
        // Ignore incidental invalid signatures if a unique valid directory
        // exists elsewhere in the legacy image.
        let Ok((init, falcon)) = bit_directory(rom, layout, offset) else {
            continue;
        };
        if bit_header_offset.is_some() {
            return Err(invalid);
        }
        bit_header_offset = Some(offset);
        init_table = init;
        falcon_data_table = falcon;
    }
    if saw_signature && bit_header_offset.is_none() {
        return Err(invalid);
    }
    Ok(VbiosRomInfo {
        image0_len,
        uefi_skip: layout.uefi_skip,
        bit_header_offset,
        init_table,
        falcon_data_table,
        has_devinit_token: falcon_data_table.is_some(),
    })
}

/// Parses image headers and the BIT directory in a supplied PCI Expansion ROM
/// beginning at the first legacy PCI image. Does not parse any table payload,
/// extract firmware, acquire a ROM from hardware, or report graphics readiness.
pub fn parse_vbios_rom(rom: &[u8]) -> Result<VbiosRomInfo, NvStatus> {
    parse_vbios_directory(rom, rom_layout(rom)?)
}

/// Metadata for one declared, nonempty Devinit input region.
/// This records a length and coordinates only; it never accesses the region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DevinitSpan {
    pub logical_offset: u16,
    pub byte_length: u16,
    pub rom_offset: usize,
}

/// Metadata needed to describe GM200 board-specific initialization inputs.
/// The Falcon table pointer is not followed. No firmware is parsed or loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DevinitRomMetadata {
    pub devinit_tables: DevinitSpan,
    pub boot_scripts: DevinitSpan,
    pub falcon_table_logical_offset: u32,
    pub falcon_table_rom_offset: usize,
}

fn devinit_span(layout: RomLayout, pointer: u16, length: u16) -> Result<DevinitSpan, NvStatus> {
    if pointer == 0 || length == 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    Ok(DevinitSpan {
        logical_offset: pointer,
        byte_length: length,
        rom_offset: layout.resolve_span(usize::from(pointer), usize::from(length))?,
    })
}

/// Read only the versioned I/p directory structures specified by NVIDIA's
/// BIOS Information Table documentation, as required by the GM200 Devinit
/// interface in Linux v6.12 Nouveau. Validate image ranges for the two
/// declared input spans and the Falcon table location, without reading
/// those spans or following the Falcon table pointer.
pub fn parse_devinit_metadata(rom: &[u8]) -> Result<DevinitRomMetadata, NvStatus> {
    let layout = rom_layout(rom)?;
    let directory = parse_vbios_directory(rom, layout)?;
    let init = directory.init_table.ok_or(NvStatus::NOT_SUPPORTED)?;
    let falcon = directory.falcon_data_table.ok_or(NvStatus::NOT_SUPPORTED)?;
    if init.version != 1 || init.data_length < 28 || falcon.version != 2 || falcon.data_length < 4 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let invalid = NvStatus::INVALID_ARGUMENT;
    // These are the documented pointer/length fields of the I directory,
    // not the Devinit tables or script payloads themselves.
    let init_meta = rom
        .get(init.rom_offset..init.rom_offset.checked_add(28).ok_or(invalid)?)
        .ok_or(invalid)?;
    let devinit_tables = devinit_span(
        layout,
        le16(init_meta, 20).ok_or(invalid)?,
        le16(init_meta, 22).ok_or(invalid)?,
    )?;
    let boot_scripts = devinit_span(
        layout,
        le16(init_meta, 24).ok_or(invalid)?,
        le16(init_meta, 26).ok_or(invalid)?,
    )?;
    let p_meta = rom
        .get(falcon.rom_offset..falcon.rom_offset.checked_add(4).ok_or(invalid)?)
        .ok_or(invalid)?;
    let falcon_table_logical_offset =
        u32::from_le_bytes([p_meta[0], p_meta[1], p_meta[2], p_meta[3]]);
    if falcon_table_logical_offset == 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let falcon_table_rom_offset = layout.resolve_span(
        usize::try_from(falcon_table_logical_offset).map_err(|_| invalid)?,
        1,
    )?;
    Ok(DevinitRomMetadata {
        devinit_tables,
        boot_scripts,
        falcon_table_logical_offset,
        falcon_table_rom_offset,
    })
}

/// Validated descriptor metadata, not firmware bytes or execution authority.
/// Only the declared opaque application-data range is available to the
/// private prepared-PMU transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200DevinitApplicationMetadata {
    pub directory_version: u8,
    pub descriptor_version: u8,
    pub boot_bytes: u32,
    pub code_bytes: u32,
    pub data_bytes: u32,
    pub(crate) boot_rom_offset: usize,
    pub(crate) boot_pmu_offset: u32,
    pub(crate) code_rom_offset: usize,
    pub(crate) code_pmu_offset: u32,
    pub(crate) data_rom_offset: usize,
    pub(crate) data_pmu_offset: u32,
    pub(crate) args_pmu_offset: u32,
    pub(crate) init_pmu_offset: u32,
}

fn le32(bytes: &[u8], offset: usize) -> Option<u32> {
    let p = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([p[0], p[1], p[2], p[3]]))
}

/// GM200 v1 application descriptor geometry from the MIT-licensed
/// Linux v6.12 Nouveau bios/pmu.c (Copyright 2014 Red Hat Inc.).
/// This routine reads only directory/header metadata and checks all opaque
/// source ranges. It never reads, returns, modifies or decodes their bytes.
pub fn inspect_gm200_devinit_application(
    rom: &[u8],
) -> Result<Gm200DevinitApplicationMetadata, NvStatus> {
    let layout = rom_layout(rom)?;
    let init = parse_devinit_metadata(rom)?;
    let invalid = NvStatus::INVALID_ARGUMENT;
    let table_logical = usize::try_from(init.falcon_table_logical_offset).map_err(|_| invalid)?;
    let table = layout.resolve_span(table_logical, 6)?;
    let h = rom
        .get(table..table.checked_add(6).ok_or(invalid)?)
        .ok_or(invalid)?;
    // The observed GM200 directory and fixed descriptor are version 1;
    // unknown descriptor layouts are not treated as this format.
    if h[0] != 1 || h[1] < 6 || h[2] < 6 || h[4] != 1 || h[5] != 48 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let header_len = usize::from(h[1]);
    let entry_len = usize::from(h[2]);
    let count = usize::from(h[3]);
    let table_len = header_len
        .checked_add(entry_len.checked_mul(count).ok_or(invalid)?)
        .ok_or(invalid)?;
    layout.resolve_span(table_logical, table_len)?;
    let entries = rom
        .get(table + header_len..table.checked_add(table_len).ok_or(invalid)?)
        .ok_or(invalid)?;
    let mut desc_logical = None;
    for entry in entries.chunks_exact(entry_len) {
        // The Nouveau GM200 Devinit path explicitly selects this application.
        if entry[0] == 4 {
            let pointer = le32(entry, 2).ok_or(invalid)?;
            if pointer == 0 || desc_logical.is_some() {
                return Err(invalid);
            }
            desc_logical = Some(usize::try_from(pointer).map_err(|_| invalid)?);
        }
    }
    let desc_logical = desc_logical.ok_or(NvStatus::NOT_SUPPORTED)?;
    let desc = layout.resolve_span(desc_logical, 48)?;
    let d = rom
        .get(desc..desc.checked_add(48).ok_or(invalid)?)
        .ok_or(invalid)?;
    let boot_bytes = le32(d, 28)
        .ok_or(invalid)?
        .checked_sub(le32(d, 24).ok_or(invalid)?)
        .ok_or(invalid)?;
    let code_bytes = le32(d, 32).ok_or(invalid)?;
    let data_bytes = le32(d, 44).ok_or(invalid)?;
    if boot_bytes == 0 || code_bytes == 0 || data_bytes == 0 {
        return Err(invalid);
    }
    let boot_logical = desc_logical.checked_add(48).ok_or(invalid)?;
    let code_logical = boot_logical
        .checked_add(usize::try_from(boot_bytes).map_err(|_| invalid)?)
        .ok_or(invalid)?;
    let data_logical = boot_logical
        .checked_add(usize::try_from(le32(d, 36).ok_or(invalid)?).map_err(|_| invalid)?)
        .ok_or(invalid)?;
    let boot_rom_offset = layout.resolve_span(
        boot_logical,
        usize::try_from(boot_bytes).map_err(|_| invalid)?,
    )?;
    let code_rom_offset = layout.resolve_span(
        code_logical,
        usize::try_from(code_bytes).map_err(|_| invalid)?,
    )?;
    let boot_pmu_offset = le32(d, 16)
        .ok_or(invalid)?
        .checked_add(le32(d, 24).ok_or(invalid)?)
        .ok_or(invalid)?;
    let code_pmu_offset = boot_pmu_offset.checked_add(boot_bytes).ok_or(invalid)?;
    code_pmu_offset.checked_add(code_bytes).ok_or(invalid)?;
    let data_rom_offset = layout.resolve_span(
        data_logical,
        usize::try_from(data_bytes).map_err(|_| invalid)?,
    )?;
    let data_pmu_offset = le32(d, 40).ok_or(invalid)?;
    data_pmu_offset.checked_add(data_bytes).ok_or(invalid)?;
    Ok(Gm200DevinitApplicationMetadata {
        directory_version: h[0],
        descriptor_version: h[4],
        boot_bytes,
        code_bytes,
        data_bytes,
        boot_rom_offset,
        boot_pmu_offset,
        code_rom_offset,
        code_pmu_offset,
        data_rom_offset,
        data_pmu_offset,
        args_pmu_offset: le32(d, 12).ok_or(invalid)?,
        init_pmu_offset: le32(d, 8).ok_or(invalid)?,
    })
}

/// Source geometry only for the normal word-granular Devinit data transfer.
#[derive(Clone, Copy)]
pub(crate) struct Gm200BoardRegion {
    pub rom_offset: usize,
    pub declared_bytes: u32,
    pub submitted_bytes: u32,
}

pub(crate) fn gm200_board_region_metadata(rom: &[u8]) -> Result<[Gm200BoardRegion; 2], NvStatus> {
    let layout = rom_layout(rom)?;
    let meta = parse_devinit_metadata(rom)?;
    let invalid = NvStatus::INVALID_ARGUMENT;
    let region = |span: DevinitSpan| {
        let declared = u32::from(span.byte_length);
        let submitted = declared.checked_add(3).ok_or(invalid)? & !3;
        let logical = usize::from(span.logical_offset);
        let len = usize::try_from(submitted).map_err(|_| invalid)?;
        // Nouveau's word loop includes the whole final source word. Do not
        // invent padding, cross an image, or expose those bytes to callers.
        // This GM200 variant supports the actual legacy-image board ranges.
        if logical >= layout.first_end
            || logical
                .checked_add(len)
                .is_none_or(|end| end > layout.first_end)
        {
            return Err(invalid);
        }
        let offset = layout.resolve_span(logical, len)?;
        if offset != span.rom_offset {
            return Err(invalid);
        }
        Ok(Gm200BoardRegion {
            rom_offset: offset,
            declared_bytes: declared,
            submitted_bytes: submitted,
        })
    };
    Ok([region(meta.devinit_tables)?, region(meta.boot_scripts)?])
}

/// Source-only requirements of a structurally compatible GM200 Devinit image.
/// This is not a capacity, authentication, hardware ownership or POST receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200DevinitSourceGeometry {
    pub application: Gm200DevinitApplicationMetadata,
    pub boot_transfer_bytes: u32,
    pub code_transfer_bytes: u32,
    pub instruction_zero_tail_bytes: u32,
    pub required_imem_end: u32,
    pub initial_dmem_end: u32,
    pub table_word_bytes: u32,
    pub script_word_bytes: u32,
}

/// Reject static word/block alignment, entry and rounded source-region
/// failures before a host attempts any PMU reset. Actual reported capacities
/// and board argument
/// destinations must still be independently validated during staging.
pub fn inspect_gm200_devinit_source_geometry(
    rom: &[u8],
) -> Result<Gm200DevinitSourceGeometry, NvStatus> {
    let app = inspect_gm200_devinit_application(rom)?;
    let regions = gm200_board_region_metadata(rom)?;
    let invalid = NvStatus::INVALID_ARGUMENT;
    let padded = |len: u32| {
        if len == 0 || len & 3 != 0 {
            None
        } else {
            len.checked_add(255).map(|n| n & !255)
        }
    };
    let boot_padded = padded(app.boot_bytes).ok_or(invalid)?;
    let code_padded = padded(app.code_bytes).ok_or(invalid)?;
    let boot_end = app
        .boot_pmu_offset
        .checked_add(app.boot_bytes)
        .ok_or(invalid)?;
    let imem_end = app
        .code_pmu_offset
        .checked_add(code_padded)
        .ok_or(invalid)?;
    let dmem_end = app
        .data_pmu_offset
        .checked_add(app.data_bytes)
        .ok_or(invalid)?;
    let arg = app.args_pmu_offset.checked_add(8).ok_or(invalid)?;
    if app.boot_pmu_offset & 255 != 0
        || app.code_pmu_offset & 255 != 0
        || app.boot_pmu_offset.checked_add(boot_padded) != Some(app.code_pmu_offset)
        || app.data_pmu_offset & 3 != 0
        || app.data_bytes & 3 != 0
        || app.init_pmu_offset & 3 != 0
        || app.init_pmu_offset < app.boot_pmu_offset
        || app.init_pmu_offset >= boot_end
        || arg & 3 != 0
        || arg < app.data_pmu_offset
        || arg.checked_add(4).is_none_or(|end| end > dmem_end)
    {
        return Err(invalid);
    }
    Ok(Gm200DevinitSourceGeometry {
        application: app,
        boot_transfer_bytes: boot_padded,
        code_transfer_bytes: code_padded,
        instruction_zero_tail_bytes: (boot_padded - app.boot_bytes)
            + (code_padded - app.code_bytes),
        required_imem_end: imem_end,
        initial_dmem_end: dmem_end,
        table_word_bytes: regions[0].submitted_bytes,
        script_word_bytes: regions[1].submitted_bytes,
    })
}

/// Projected destination ranges derived only from the three descriptor-owned
/// argument words in the initial application-data image. This is an offline
/// expectation: real PMU readback and reported capacity remain authoritative.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200ProjectedBoardGeometry {
    pub(crate) arguments_root: u32,
    pub table_start: u32,
    pub table_end: u32,
    pub scripts_start: u32,
    pub scripts_end: u32,
    pub required_dmem_end: u32,
}

pub fn inspect_gm200_projected_board_geometry(
    rom: &[u8],
) -> Result<Gm200ProjectedBoardGeometry, NvStatus> {
    let g = inspect_gm200_devinit_source_geometry(rom)?;
    let app = g.application;
    let invalid = NvStatus::INVALID_ARGUMENT;
    // In the existing staging order the initial application data is copied
    // unchanged before any firmware executes. Resolve an argument address
    // against that source span, not against a ROM-relative destination or a
    // guessed DMEM capacity. Never expose the surrounding opaque bytes.
    let word = |address: u32| -> Result<u32, NvStatus> {
        if address & 3 != 0
            || address < app.data_pmu_offset
            || address
                .checked_add(4)
                .is_none_or(|end| end > g.initial_dmem_end)
        {
            return Err(invalid);
        }
        let rel = usize::try_from(address - app.data_pmu_offset).map_err(|_| invalid)?;
        let offset = app.data_rom_offset.checked_add(rel).ok_or(invalid)?;
        le32(rom, offset).ok_or(invalid)
    };
    let arguments = word(app.args_pmu_offset.checked_add(8).ok_or(invalid)?)?;
    let table_start = word(arguments.checked_add(8).ok_or(invalid)?)?;
    let scripts_start = word(arguments.checked_add(16).ok_or(invalid)?)?;
    let table_end = table_start.checked_add(g.table_word_bytes).ok_or(invalid)?;
    let scripts_end = scripts_start
        .checked_add(g.script_word_bytes)
        .ok_or(invalid)?;
    let disjoint = |a: (u32, u32), b: (u32, u32)| a.1 <= b.0 || b.1 <= a.0;
    let initial = (app.data_pmu_offset, g.initial_dmem_end);
    let table = (table_start, table_end);
    let scripts = (scripts_start, scripts_end);
    if table_start & 3 != 0
        || scripts_start & 3 != 0
        || !disjoint(table, scripts)
        || !disjoint(table, initial)
        || !disjoint(scripts, initial)
    {
        return Err(invalid);
    }
    Ok(Gm200ProjectedBoardGeometry {
        arguments_root: arguments,
        table_start,
        table_end,
        scripts_start,
        scripts_end,
        required_dmem_end: g.initial_dmem_end.max(table_end).max(scripts_end),
    })
}

/// Deliberate size and request limits for one metadata-only input operation.
/// The callback's actual byte counts, not these limits, determine validity.
pub const MAX_EXPANSION_ROM_INPUT: usize = 1024 * 1024;
const EXPANSION_ROM_READ_CHUNK: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpansionRomInputError<E> {
    Transport(E),
    InexactRead,
    InvalidMetadata(NvStatus),
}

fn read_rom_exact<E>(
    scratch: &mut [u8],
    offset: usize,
    length: usize,
    read: &mut impl FnMut(u32, &mut [u8]) -> Result<usize, E>,
) -> Result<(), ExpansionRomInputError<E>> {
    let invalid = || ExpansionRomInputError::InvalidMetadata(NvStatus::INVALID_ARGUMENT);
    let end = offset.checked_add(length).ok_or_else(invalid)?;
    let dest = scratch.get_mut(offset..end).ok_or_else(invalid)?;
    let pos = u32::try_from(offset).map_err(|_| invalid())?;
    if dest.is_empty() || read(pos, dest).map_err(ExpansionRomInputError::Transport)? != length {
        return Err(ExpansionRomInputError::InexactRead);
    }
    Ok(())
}

/// A validated ROM image borrowed from the input allocation. Fields are
/// private; no raw bytes or owned payload can be returned by this API.
/// Layout validity is not proof of adapter ownership or authentication.
pub struct ValidatedExpansionRom<'rom> {
    rom: &'rom [u8],
    metadata: DevinitRomMetadata,
}

impl ValidatedExpansionRom<'_> {
    pub fn metadata(&self) -> DevinitRomMetadata {
        self.metadata
    }

    pub fn source_geometry(&self) -> Result<Gm200DevinitSourceGeometry, NvStatus> {
        inspect_gm200_devinit_source_geometry(self.rom)
    }

    pub fn projected_board_geometry(&self) -> Result<Gm200ProjectedBoardGeometry, NvStatus> {
        inspect_gm200_projected_board_geometry(self.rom)
    }

    pub fn extent_bytes(&self) -> usize {
        self.rom.len()
    }

    /// Corroborate the exact direct legacy PCIR identity against an
    /// independently obtained PCI identity, never infer it from this ROM.
    /// PCI firmware data structure: UEFI PCI Bus Support, EDK II Pci22.h.
    /// Device-ID lists/aliases are not interpreted by this narrow check.
    pub fn matches_legacy_pci_identity(&self, vendor: u16, device: u16) -> bool {
        if vendor == 0 || vendor == u16::MAX || device == 0 || device == u16::MAX {
            return false;
        }
        let Some(pcir) = le16(self.rom, 0x18).map(usize::from) else {
            return false;
        };
        le16(self.rom, pcir + 4) == Some(vendor) && le16(self.rom, pcir + 6) == Some(device)
    }
}

fn inspect_expansion_rom_inner<'rom, E>(
    scratch: &'rom mut [u8],
    read: &mut impl FnMut(u32, &mut [u8]) -> Result<usize, E>,
) -> Result<ValidatedExpansionRom<'rom>, ExpansionRomInputError<E>> {
    // Obtain only image header fields until the authoritative declared
    // extent is known. No oversized read or EOF convention is assumed.
    let invalid = || ExpansionRomInputError::InvalidMetadata(NvStatus::INVALID_ARGUMENT);
    let mut start = 0usize;
    let chain_end = loop {
        read_rom_exact(scratch, start, 0x1a, read)?;
        let signature = &scratch[start..start + 2];
        if signature != [0x55, 0xaa]
            && (start == 0 || (signature != [0x77, 0xbb] && signature != b"VN"))
        {
            return Err(invalid());
        }
        let rel = usize::from(le16(scratch, start + 0x18).ok_or_else(invalid)?);
        if rel < 0x1a {
            return Err(invalid());
        }
        let pcir = start.checked_add(rel).ok_or_else(invalid)?;
        read_rom_exact(scratch, pcir, 0x16, read)?;
        let header = &scratch[pcir..pcir + 0x16];
        let sig = &header[..4];
        if sig != b"PCIR" && (start == 0 || (sig != b"RGIS" && sig != b"NPDS")) {
            return Err(invalid());
        }
        let header_len = usize::from(le16(header, 0x0a).ok_or_else(invalid)?);
        let units = usize::from(le16(header, 0x10).ok_or_else(invalid)?);
        let kind = header[0x14];
        let nominal_end = start
            .checked_add(units.checked_mul(512).ok_or_else(invalid)?)
            .ok_or_else(invalid)?;
        let header_end = pcir.checked_add(header_len).ok_or_else(invalid)?;
        if header_len < 0x16
            || units == 0
            || nominal_end > scratch.len()
            || header_end > nominal_end
        {
            return Err(invalid());
        }
        let npde = header_end.checked_add(15).ok_or_else(invalid)? & !15;
        if kind != 0x70 && npde.checked_add(4).is_some_and(|end| end <= nominal_end) {
            read_rom_exact(scratch, npde, 4, read)?;
            if &scratch[npde..npde + 4] == b"NPDE" {
                if npde.checked_add(0x0b).is_none_or(|end| end > nominal_end) {
                    return Err(invalid());
                }
                read_rom_exact(scratch, npde, 0x0b, read)?;
            }
        }
        // Decode exact same image metadata as the supplied-file parser.
        let image = image_info(scratch, start).ok_or_else(invalid)?;
        if start == 0 && image.code_type != 0 {
            return Err(invalid());
        }
        if image.last {
            break image.end;
        }
        if image.end <= start || image.end >= scratch.len() {
            return Err(invalid());
        }
        start = image.end;
    };
    // Fill the entire declared extent with authentic, exact-count data.
    // Do not feed the parser a sparse/zero-filled reconstruction.
    for offset in (0..chain_end).step_by(EXPANSION_ROM_READ_CHUNK) {
        read_rom_exact(
            scratch,
            offset,
            (chain_end - offset).min(EXPANSION_ROM_READ_CHUNK),
            read,
        )?;
    }
    let rom = &scratch[..chain_end];
    if rom_layout(rom)
        .map_err(ExpansionRomInputError::InvalidMetadata)?
        .chain_end
        != chain_end
    {
        return Err(invalid());
    }
    let metadata = parse_devinit_metadata(rom).map_err(ExpansionRomInputError::InvalidMetadata)?;
    Ok(ValidatedExpansionRom { rom, metadata })
}

struct ClearRomScratch<'a>(&'a mut [u8]);
impl Drop for ClearRomScratch<'_> {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

/// Supply the exact validated image only for a scoped consumer. The fixed
/// result type cannot borrow the image; neither this wrapper nor its public
/// metadata methods expose the opaque bytes. Clear scratch on either result
/// and on unwind, including a consumer that returns an error.
/// Production caller is responsible for authentic same-device ownership.
pub fn with_validated_expansion_rom<E, T>(
    scratch: &mut [u8],
    mut read: impl FnMut(u32, &mut [u8]) -> Result<usize, E>,
    consume: impl for<'rom> FnOnce(ValidatedExpansionRom<'rom>) -> T,
) -> Result<T, ExpansionRomInputError<E>> {
    let cap = scratch.len().min(MAX_EXPANSION_ROM_INPUT);
    let clear = ClearRomScratch(&mut scratch[..cap]);
    clear.0.fill(0);
    let rom = inspect_expansion_rom_inner(clear.0, &mut read)?;
    Ok(consume(rom))
}

/// Metadata-only input from a synchronous owner-supplied expansion ROM reader.
/// The reader receives bounded exact offset/length requests. Opaque bytes are
/// transient and never returned; the caller's scratch is cleared on all paths.
/// It must supply the normalized PCI expansion ROM, not a prefixed ROM file.
pub fn inspect_expansion_rom_metadata<E>(
    scratch: &mut [u8],
    read: impl FnMut(u32, &mut [u8]) -> Result<usize, E>,
) -> Result<DevinitRomMetadata, ExpansionRomInputError<E>> {
    with_validated_expansion_rom(scratch, read, |rom| rom.metadata())
}

#[cfg(test)]
pub(crate) fn artificial_gm200_devinit_metadata_rom() -> [u8; 2048] {
    // No authentic firmware or executable bytes are present.
    let mut rom = [0u8; 2048];
    rom[..2].copy_from_slice(&[0x55, 0xaa]);
    rom[0x18..0x1a].copy_from_slice(&0x40u16.to_le_bytes());
    rom[0x40..0x44].copy_from_slice(b"PCIR");
    rom[0x4a..0x4c].copy_from_slice(&0x18u16.to_le_bytes());
    rom[0x50..0x52].copy_from_slice(&4u16.to_le_bytes());
    rom[0x55] = 0x80;
    rom[0x100..0x10c].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 1, 12, 6, 2, 0]);
    rom[0x10b] = 0u8.wrapping_sub(
        rom[0x100..0x10c]
            .iter()
            .fold(0u8, |a, b| a.wrapping_add(*b)),
    );
    rom[0x10c..0x118].copy_from_slice(&[b'I', 1, 28, 0, 0x80, 1, b'p', 2, 4, 0, 0xc0, 1]);
    for (n, val) in [0x200u16, 16, 0x240, 16].iter().enumerate() {
        let at = 0x180 + 20 + n * 2;
        rom[at..at + 2].copy_from_slice(&val.to_le_bytes());
    }
    rom[0x1c0..0x1c4].copy_from_slice(&0x400u32.to_le_bytes());
    rom[0x400..0x406].copy_from_slice(&[1, 6, 6, 1, 1, 48]);
    rom[0x406..0x40c].copy_from_slice(&[4, 0, 0, 5, 0, 0]);
    for (field, val) in [
        (12, 64u32),
        (24, 0u32),
        (28, 256),
        (32, 4),
        (36, 260),
        (40, 64),
        (44, 16),
    ] {
        let at = 0x500 + field;
        rom[at..at + 4].copy_from_slice(&val.to_le_bytes());
    }
    // Four artificial, non-firmware data words; all boot/code bytes are zero.
    rom[0x634..0x644].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
    rom
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(rom: &mut [u8], start: usize, units: u16, code_type: u8, last: bool) {
        rom[start..start + 2].copy_from_slice(&[0x55, 0xaa]);
        rom[start + 0x18..start + 0x1a].copy_from_slice(&0x40u16.to_le_bytes());
        rom[start + 0x40..start + 0x44].copy_from_slice(b"PCIR");
        rom[start + 0x4a..start + 0x4c].copy_from_slice(&0x18u16.to_le_bytes());
        rom[start + 0x50..start + 0x52].copy_from_slice(&units.to_le_bytes());
        rom[start + 0x54] = code_type;
        rom[start + 0x55] = if last { 0x80 } else { 0 };
    }

    fn directory(rom: &mut [u8], offset: usize, entries: &[(u8, u8, u16, u16)]) {
        let header = &mut rom[offset..offset + 12];
        header.copy_from_slice(&[
            0xff,
            0xb8,
            b'B',
            b'I',
            b'T',
            0,
            0,
            1,
            12,
            6,
            entries.len() as u8,
            0,
        ]);
        header[11] = 0u8.wrapping_sub(header.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)));
        for (n, (id, version, len, pointer)) in entries.iter().enumerate() {
            let entry = &mut rom[offset + 12 + n * 6..offset + 12 + (n + 1) * 6];
            entry[0] = *id;
            entry[1] = *version;
            entry[2..4].copy_from_slice(&len.to_le_bytes());
            entry[4..6].copy_from_slice(&pointer.to_le_bytes());
        }
    }

    #[test]
    fn vbios_bit_metadata_reports_real_directory_fields() {
        let mut rom = [0u8; 1024];
        image(&mut rom, 0, 2, 0, true);
        directory(
            &mut rom,
            0x100,
            &[(b'I', 1, 28, 0x200), (b'p', 2, 4, 0x300)],
        );
        let info = parse_vbios_rom(&rom).unwrap();
        assert_eq!(info.image0_len, 1024);
        assert_eq!(info.uefi_skip, 0);
        assert_eq!(info.bit_header_offset, Some(0x100));
        assert_eq!(
            info.init_table,
            Some(BitTokenInfo {
                version: 1,
                data_length: 28,
                logical_offset: 0x200,
                rom_offset: 0x200
            })
        );
        assert_eq!(
            info.falcon_data_table,
            Some(BitTokenInfo {
                version: 2,
                data_length: 4,
                logical_offset: 0x300,
                rom_offset: 0x300
            })
        );
        assert!(info.has_devinit_token);
    }

    #[test]
    fn vbios_bit_metadata_null_absent_and_nonmatching_tokens() {
        let mut rom = [0u8; 1024];
        image(&mut rom, 0, 2, 0, true);
        assert_eq!(parse_vbios_rom(&rom).unwrap().bit_header_offset, None);
        directory(&mut rom, 0x100, &[(b'p', 2, 4, 0), (b'M', 1, 8, 0x300)]);
        let info = parse_vbios_rom(&rom).unwrap();
        assert_eq!(info.bit_header_offset, Some(0x100));
        assert_eq!(info.init_table, None);
        assert_eq!(info.falcon_data_table, None);
        assert!(!info.has_devinit_token);
    }

    #[test]
    fn vbios_bit_metadata_rejects_unbounded_or_malformed_directories() {
        let mut rom = [0u8; 1024];
        image(&mut rom, 0, 2, 0, true);
        directory(&mut rom, 0x100, &[(b'I', 1, 28, 0x200)]);
        let invalid = Err(NvStatus::INVALID_ARGUMENT);
        assert_eq!(parse_vbios_rom(&rom[..1023]), invalid);
        rom[0x10b] ^= 1; // invalid BIT header checksum
        assert_eq!(parse_vbios_rom(&rom), invalid);
        directory(&mut rom, 0x100, &[(b'I', 1, 28, 0x3f0)]);
        assert_eq!(parse_vbios_rom(&rom), invalid);
        directory(&mut rom, 0x100, &[(b'I', 1, 0, 0x200)]);
        assert_eq!(parse_vbios_rom(&rom), invalid);
        directory(
            &mut rom,
            0x100,
            &[(b'I', 1, 28, 0x200), (b'I', 1, 28, 0x300)],
        );
        assert_eq!(parse_vbios_rom(&rom), invalid);
        rom[0x100..0x130].fill(0);
        directory(
            &mut rom,
            0x3e0,
            &[(b'p', 1, 4, 0x300), (b'I', 1, 28, 0x200)],
        );
        rom[0x3ea] = 4; // declared table runs past the image
        rom[0x3eb] = 0;
        let sum = rom[0x3e0..0x3ec]
            .iter()
            .fold(0u8, |sum, b| sum.wrapping_add(*b));
        rom[0x3eb] = 0u8.wrapping_sub(sum);
        assert_eq!(parse_vbios_rom(&rom), invalid);
        rom[0x18..0x1a].copy_from_slice(&0x3f8u16.to_le_bytes());
        assert_eq!(parse_vbios_rom(&rom), invalid);
    }

    #[test]
    fn vbios_bit_metadata_resolves_uefi_and_vendor_image_extent() {
        let mut rom = [0u8; 1536];
        image(&mut rom, 0, 1, 0, false);
        image(&mut rom, 512, 1, 3, false);
        image(&mut rom, 1024, 1, 0xe0, true);
        directory(
            &mut rom,
            0x100,
            &[(b'I', 1, 28, 0x180), (b'p', 2, 4, 0x220)],
        );
        let info = parse_vbios_rom(&rom).unwrap();
        assert_eq!(info.image0_len, 512);
        assert_eq!(info.uefi_skip, 512);
        assert_eq!(info.falcon_data_table.unwrap().rom_offset, 0x420);
        assert_eq!(info.init_table.unwrap().rom_offset, 0x180);

        // NVIDIA NPDE is authoritative even when the standard PCIR
        // marks the legacy image as last. Only these metadata bytes matter.
        rom[0x55] = 0x80;
        rom[0x60..0x64].copy_from_slice(b"NPDE");
        rom[0x68..0x6a].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(parse_vbios_rom(&rom).unwrap(), info);
        assert_eq!(
            parse_vbios_rom(&rom[..1535]),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    fn init_metadata(rom: &mut [u8], offset: usize, tables: (u16, u16), scripts: (u16, u16)) {
        for (n, field) in [tables.0, tables.1, scripts.0, scripts.1]
            .iter()
            .enumerate()
        {
            let start = offset + 20 + 2 * n;
            rom[start..start + 2].copy_from_slice(&field.to_le_bytes());
        }
    }

    #[test]
    fn devinit_metadata_reports_declared_ranges_without_payload_access() {
        let mut rom = [0u8; 1024];
        image(&mut rom, 0, 2, 0, true);
        directory(
            &mut rom,
            0x100,
            &[(b'I', 1, 28, 0x180), (b'p', 2, 4, 0x1c0)],
        );
        init_metadata(&mut rom, 0x180, (0x200, 40), (0x300, 112));
        rom[0x1c0..0x1c4].copy_from_slice(&0x380u32.to_le_bytes());
        let meta = parse_devinit_metadata(&rom).unwrap();
        assert_eq!(
            meta.devinit_tables,
            DevinitSpan {
                logical_offset: 0x200,
                byte_length: 40,
                rom_offset: 0x200,
            }
        );
        assert_eq!(
            meta.boot_scripts,
            DevinitSpan {
                logical_offset: 0x300,
                byte_length: 112,
                rom_offset: 0x300,
            }
        );
        assert_eq!(meta.falcon_table_logical_offset, 0x380);
        assert_eq!(meta.falcon_table_rom_offset, 0x380);
        // Referents contain no constructed script or firmware bytes.
        assert!(rom[0x200..].iter().all(|b| *b == 0));
    }

    #[test]
    fn devinit_metadata_validates_relocated_falcon_directory() {
        let mut rom = [0u8; 1536];
        image(&mut rom, 0, 1, 0, false);
        image(&mut rom, 512, 1, 3, false);
        image(&mut rom, 1024, 1, 0xe0, true);
        directory(
            &mut rom,
            0x100,
            &[(b'I', 1, 28, 0x140), (b'p', 2, 4, 0x160)],
        );
        init_metadata(&mut rom, 0x140, (0x180, 16), (0x1a0, 16));
        rom[0x160..0x164].copy_from_slice(&0x240u32.to_le_bytes());
        let meta = parse_devinit_metadata(&rom).unwrap();
        assert_eq!(meta.falcon_table_rom_offset, 0x440);
        assert_eq!(meta.devinit_tables.rom_offset, 0x180);
        assert_eq!(meta.boot_scripts.rom_offset, 0x1a0);
        rom[0x160..0x164].copy_from_slice(&0x400u32.to_le_bytes());
        assert_eq!(
            parse_devinit_metadata(&rom),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn devinit_metadata_rejects_missing_unsupported_or_unbounded_fields() {
        let mut rom = [0u8; 1024];
        image(&mut rom, 0, 2, 0, true);
        let unsupported = Err(NvStatus::NOT_SUPPORTED);
        let invalid = Err(NvStatus::INVALID_ARGUMENT);
        assert_eq!(parse_devinit_metadata(&rom), unsupported);
        directory(
            &mut rom,
            0x100,
            &[(b'I', 2, 28, 0x180), (b'p', 2, 4, 0x1c0)],
        );
        assert_eq!(parse_devinit_metadata(&rom), unsupported);
        directory(
            &mut rom,
            0x100,
            &[(b'I', 1, 27, 0x180), (b'p', 2, 4, 0x1c0)],
        );
        assert_eq!(parse_devinit_metadata(&rom), unsupported);
        directory(
            &mut rom,
            0x100,
            &[(b'I', 1, 28, 0x180), (b'p', 1, 4, 0x1c0)],
        );
        assert_eq!(parse_devinit_metadata(&rom), unsupported);
        directory(
            &mut rom,
            0x100,
            &[(b'I', 1, 28, 0x180), (b'p', 2, 4, 0x1c0)],
        );
        assert_eq!(parse_devinit_metadata(&rom), unsupported);
        init_metadata(&mut rom, 0x180, (0x3f0, 32), (0x300, 112));
        assert_eq!(parse_devinit_metadata(&rom), invalid);
        init_metadata(&mut rom, 0x180, (0x200, 40), (0x300, 112));
        assert_eq!(parse_devinit_metadata(&rom), unsupported);
        rom[0x1c0..0x1c4].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        assert_eq!(parse_devinit_metadata(&rom), invalid);
    }

    #[test]
    fn expansion_rom_input_uses_exact_declared_extent_and_clears_opaque_bytes() {
        let mut rom = [0u8; 1536];
        image(&mut rom, 0, 1, 0, false);
        image(&mut rom, 512, 1, 3, false);
        image(&mut rom, 1024, 1, 0xe0, true);
        directory(
            &mut rom,
            0x100,
            &[(b'I', 1, 28, 0x140), (b'p', 2, 4, 0x160)],
        );
        init_metadata(&mut rom, 0x140, (0x180, 16), (0x1a0, 16));
        rom[0x160..0x164].copy_from_slice(&0x240u32.to_le_bytes());
        let mut scratch = [0xa5u8; 2048];
        let got = inspect_expansion_rom_metadata(&mut scratch, |offset, dst| {
            let pos = offset as usize;
            let source = rom.get(pos..pos + dst.len()).ok_or(99u8)?;
            dst.copy_from_slice(source);
            Ok::<usize, u8>(dst.len())
        })
        .unwrap();
        assert_eq!(got, parse_devinit_metadata(&rom).unwrap());
        assert!(scratch.iter().all(|b| *b == 0));
    }

    #[test]
    fn expansion_rom_input_refuses_inexact_transport_and_declared_overrun() {
        let mut rom = [0u8; 1024];
        image(&mut rom, 0, 2, 0, true);
        let mut scratch = [0xa5u8; 1024];
        let err = inspect_expansion_rom_metadata(&mut scratch, |_, dst| {
            dst.fill(0xa5);
            Ok::<usize, u8>(dst.len().saturating_sub(1))
        });
        assert_eq!(err, Err(ExpansionRomInputError::InexactRead));
        assert!(scratch.iter().all(|b| *b == 0));
        let err = inspect_expansion_rom_metadata(&mut scratch, |_, _| Err(7u8));
        assert_eq!(err, Err(ExpansionRomInputError::Transport(7)));
        assert!(scratch.iter().all(|b| *b == 0));
        rom[0x50..0x52].copy_from_slice(&3u16.to_le_bytes());
        let err = inspect_expansion_rom_metadata(&mut scratch, |offset, dst| {
            let pos = offset as usize;
            let source = rom.get(pos..pos + dst.len()).ok_or(9u8)?;
            dst.copy_from_slice(source);
            Ok::<usize, u8>(dst.len())
        });
        assert_eq!(
            err,
            Err(ExpansionRomInputError::InvalidMetadata(
                NvStatus::INVALID_ARGUMENT
            ))
        );
        assert!(scratch.iter().all(|b| *b == 0));
    }

    #[test]
    fn scoped_expansion_rom_corroborates_independent_identity_and_clears_on_consumer_error() {
        let mut rom = [0u8; 1024];
        image(&mut rom, 0, 2, 0, true);
        rom[0x44..0x46].copy_from_slice(&0x1234u16.to_le_bytes());
        rom[0x46..0x48].copy_from_slice(&0x5678u16.to_le_bytes());
        directory(
            &mut rom,
            0x100,
            &[(b'I', 1, 28, 0x140), (b'p', 2, 4, 0x160)],
        );
        init_metadata(&mut rom, 0x140, (0x180, 16), (0x1a0, 16));
        rom[0x160..0x164].copy_from_slice(&0x240u32.to_le_bytes());
        let mut scratch = [0xa5u8; 2048];
        let expected = parse_devinit_metadata(&rom).unwrap();
        let mut called = 0;
        let result = with_validated_expansion_rom(
            &mut scratch,
            |offset, dst| {
                let pos = offset as usize;
                dst.copy_from_slice(rom.get(pos..pos + dst.len()).ok_or(9u8)?);
                Ok::<usize, u8>(dst.len())
            },
            |image| {
                called += 1;
                assert_eq!(image.extent_bytes(), 1024);
                assert_eq!(image.metadata(), expected);
                assert!(image.matches_legacy_pci_identity(0x1234, 0x5678));
                assert!(!image.matches_legacy_pci_identity(0x1234, 0x5679));
                assert!(!image.matches_legacy_pci_identity(0, 0x5678));
                Err::<(), u8>(8)
            },
        );
        assert_eq!(result, Ok(Err(8)));
        assert_eq!(called, 1);
        assert!(scratch.iter().all(|b| *b == 0));

        let result = with_validated_expansion_rom(
            &mut scratch,
            |_, dst| {
                dst.fill(0xa5);
                Ok::<usize, u8>(dst.len().saturating_sub(1))
            },
            |_| {
                called += 1;
            },
        );
        assert_eq!(result, Err(ExpansionRomInputError::InexactRead));
        assert_eq!(called, 1);
        assert!(scratch.iter().all(|b| *b == 0));
    }

    #[test]
    fn scoped_expansion_rom_clears_on_consumer_unwind() {
        extern crate std;
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let mut rom = [0u8; 1024];
        image(&mut rom, 0, 2, 0, true);
        directory(
            &mut rom,
            0x100,
            &[(b'I', 1, 28, 0x140), (b'p', 2, 4, 0x160)],
        );
        init_metadata(&mut rom, 0x140, (0x180, 16), (0x1a0, 16));
        rom[0x160..0x164].copy_from_slice(&0x240u32.to_le_bytes());
        let mut scratch = [0xa5u8; 2048];
        let mut called = false;
        let thrown = catch_unwind(AssertUnwindSafe(|| {
            let _: Result<(), _> = with_validated_expansion_rom(
                &mut scratch,
                |offset, dst| {
                    let pos = offset as usize;
                    dst.copy_from_slice(rom.get(pos..pos + dst.len()).ok_or(9u8)?);
                    Ok::<usize, u8>(dst.len())
                },
                |_| {
                    called = true;
                    panic!("synthetic consumer failure");
                },
            );
        }));
        assert!(thrown.is_err());
        assert!(called);
        assert!(scratch.iter().all(|b| *b == 0));
    }

    #[test]
    fn gm200_descriptor_metadata_validates_only_declared_ranges() {
        let rom = artificial_gm200_devinit_metadata_rom();
        let info = inspect_gm200_devinit_application(&rom).unwrap();
        assert_eq!((info.directory_version, info.descriptor_version), (1, 1));
        assert_eq!(
            (info.boot_bytes, info.code_bytes, info.data_bytes),
            (256, 4, 16)
        );
        assert_eq!((info.data_rom_offset, info.data_pmu_offset), (0x634, 64));
        let mut broken = rom;
        broken[0x405] = 47;
        assert_eq!(
            inspect_gm200_devinit_application(&broken),
            Err(NvStatus::NOT_SUPPORTED)
        );
        broken = rom;
        broken[0x52c..0x530].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            inspect_gm200_devinit_application(&broken),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        broken = rom;
        broken[0x403] = 2;
        broken[0x40c..0x412].copy_from_slice(&[4, 0, 0, 5, 0, 0]);
        assert_eq!(
            inspect_gm200_devinit_application(&broken),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn gm200_preflight_rejects_static_geometry_before_hardware_access() {
        let rom = artificial_gm200_devinit_metadata_rom();
        let g = inspect_gm200_devinit_source_geometry(&rom).unwrap();
        assert_eq!((g.boot_transfer_bytes, g.code_transfer_bytes), (256, 256));
        assert_eq!(g.instruction_zero_tail_bytes, 252);
        assert_eq!(g.required_imem_end, 512);
        assert_eq!(g.initial_dmem_end, 80);
        assert_eq!((g.table_word_bytes, g.script_word_bytes), (16, 16));
        // Individually invalidate instruction alignment, data word alignment,
        // boot entry, and the arguments word. No real payload is necessary.
        for (field, value) in [(16, 4u32), (32, 3), (40, 65), (8, 256), (12, 76)] {
            let mut malformed = rom;
            malformed[0x500 + field..0x504 + field].copy_from_slice(&value.to_le_bytes());
            assert_eq!(
                inspect_gm200_devinit_source_geometry(&malformed),
                Err(NvStatus::INVALID_ARGUMENT)
            );
        }
        let mut malformed = rom;
        malformed[0x194..0x196].copy_from_slice(&2046u16.to_le_bytes());
        malformed[0x196..0x198].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(
            inspect_gm200_devinit_source_geometry(&malformed),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn gm200_projected_board_ranges_are_bounded_and_disjoint() {
        let mut rom = artificial_gm200_devinit_metadata_rom();
        // Artificial address words only: initial [64,128), table [128,144),
        // scripts [144,160). Source offsets must never become destinations.
        rom[0x52c..0x530].copy_from_slice(&64u32.to_le_bytes());
        for (at, value) in [(0x63c, 80u32), (0x64c, 128), (0x654, 144)] {
            rom[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        let g = inspect_gm200_projected_board_geometry(&rom).unwrap();
        assert_eq!(
            (g.table_start, g.table_end, g.scripts_start, g.scripts_end),
            (128, 144, 144, 160)
        );
        assert_eq!(g.required_dmem_end, 160);
        for (at, value) in [
            (0x63c, 120u32),
            (0x63c, u32::MAX),
            (0x64c, 64),
            (0x654, 132),
            (0x654, u32::MAX - 3),
            (0x654, 145),
        ] {
            let mut malformed = rom;
            malformed[at..at + 4].copy_from_slice(&value.to_le_bytes());
            assert_eq!(
                inspect_gm200_projected_board_geometry(&malformed),
                Err(NvStatus::INVALID_ARGUMENT)
            );
        }
    }

    #[test]
    fn gm200_board_region_metadata_refuses_rounded_word_crossing_image() {
        let mut rom = artificial_gm200_devinit_metadata_rom();
        // Logical last two bytes exist; the complete final word does not.
        rom[0x194..0x196].copy_from_slice(&2046u16.to_le_bytes());
        rom[0x196..0x198].copy_from_slice(&2u16.to_le_bytes());
        assert!(parse_devinit_metadata(&rom).is_ok());
        assert!(matches!(
            gm200_board_region_metadata(&rom),
            Err(NvStatus::INVALID_ARGUMENT)
        ));
    }
}
