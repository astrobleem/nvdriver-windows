//! Read-only GM200 protected-region footprint derived from Nouveau v6.12
//! nvkm/subdev/acr/gm200.c and nvfw/{acr,flcn}.h. This calculates bounded
//! source-relative ranges only; no descriptors, signatures, device allocation
//! or writes occur.
use super::gm200_acr_metadata::{Gm200GrGeometry, Gm200GraphicsGeometry};
use nv_win_abi::NvStatus;

const INVALID: NvStatus = NvStatus::INVALID_ARGUMENT;
const MAX_COMPONENT_BYTES: u32 = 16 * 1024 * 1024;
const HEADER_TABLE_BYTES: u32 = 11 * 20;
const LSB_HEADER_BYTES: u32 = 76 + 12 * 4;
const BOOT_DESCRIPTOR_BYTES: u32 = 72;
const BLOCK_ALIGNMENT: u32 = 256;
const IMAGE_ALIGNMENT: u32 = 4096;
const REGION_ALIGNMENT: u32 = 0x40000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gm200WprFootprint {
    pub used_bytes: u32,
    pub reserved_bytes: u32,
}

/// Half-open source-relative region. Never a physical GPU address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gm200WprRange {
    pub start: u32,
    pub end: u32,
}
impl Gm200WprRange {
    fn new(start: u32, len: u32) -> Result<Self, NvStatus> {
        Ok(Self {
            start,
            end: start.checked_add(len).ok_or(INVALID)?,
        })
    }
}
/// All five regions originate in a single validated graphics group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gm200WprGroupLayout {
    pub lsb_header: Gm200WprRange,
    pub image: Gm200WprRange,
    pub boot: Gm200WprRange,
    pub instructions: Gm200WprRange,
    pub data: Gm200WprRange,
    pub boot_descriptor_storage: Gm200WprRange,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gm200WprLayout {
    pub header_table: Gm200WprRange,
    pub fecs: Gm200WprGroupLayout,
    pub gpccs: Gm200WprGroupLayout,
    pub footprint: Gm200WprFootprint,
}

fn round_up(n: u32, alignment: u32) -> Result<u32, NvStatus> {
    n.checked_add(alignment - 1)
        .map(|x| x & !(alignment - 1))
        .ok_or(INVALID)
}

fn image_size(g: Gm200GrGeometry) -> Result<u32, NvStatus> {
    if g.boot_bytes == 0
        || g.boot_bytes % BLOCK_ALIGNMENT != 0
        || g.instruction_bytes == 0
        || g.data_bytes == 0
        || g.instruction_padded_bytes != round_up(g.instruction_bytes, BLOCK_ALIGNMENT)?
        || g.data_padded_bytes != round_up(g.data_bytes, BLOCK_ALIGNMENT)?
    {
        return Err(INVALID);
    }
    let n = g
        .boot_bytes
        .checked_add(g.instruction_padded_bytes)
        .and_then(|n| n.checked_add(g.data_padded_bytes))
        .ok_or(INVALID)?;
    if n != g.aligned_image_bytes || n > MAX_COMPONENT_BYTES {
        return Err(INVALID);
    }
    Ok(n)
}

fn group_layout(start: u32, g: Gm200GrGeometry) -> Result<Gm200WprGroupLayout, NvStatus> {
    let lsb_header = Gm200WprRange::new(round_up(start, BLOCK_ALIGNMENT)?, LSB_HEADER_BYTES)?;
    let image = Gm200WprRange::new(round_up(lsb_header.end, IMAGE_ALIGNMENT)?, image_size(g)?)?;
    let boot = Gm200WprRange::new(image.start, g.boot_bytes)?;
    let instructions = Gm200WprRange::new(boot.end, g.instruction_padded_bytes)?;
    let data = Gm200WprRange::new(instructions.end, g.data_padded_bytes)?;
    if data.end != image.end {
        return Err(INVALID);
    }
    let boot_descriptor_storage = Gm200WprRange::new(
        round_up(image.end, BLOCK_ALIGNMENT)?,
        round_up(BOOT_DESCRIPTOR_BYTES, BLOCK_ALIGNMENT)?,
    )?;
    Ok(Gm200WprGroupLayout {
        lsb_header,
        image,
        boot,
        instructions,
        data,
        boot_descriptor_storage,
    })
}

/// Report source-relative layout for the known two groups. It neither allocates
/// protected memory nor claims that a GPU region is available or authenticated.
pub fn inspect_gm200_wpr_layout(g: Gm200GraphicsGeometry) -> Result<Gm200WprLayout, NvStatus> {
    let header_table = Gm200WprRange::new(0, HEADER_TABLE_BYTES)?;
    let fecs = group_layout(header_table.end, g.fecs)?;
    let gpccs = group_layout(fecs.boot_descriptor_storage.end, g.gpccs)?;
    let used = gpccs.boot_descriptor_storage.end;
    let footprint = Gm200WprFootprint {
        used_bytes: used,
        reserved_bytes: round_up(used, REGION_ALIGNMENT)?,
    };
    Ok(Gm200WprLayout {
        header_table,
        fecs,
        gpccs,
        footprint,
    })
}

/// Preserve the existing footprint interface; layout is its single source of
/// truth, so a later caller cannot calculate contradictory region sizes.
pub fn inspect_gm200_wpr_footprint(
    g: Gm200GraphicsGeometry,
) -> Result<Gm200WprFootprint, NvStatus> {
    Ok(inspect_gm200_wpr_layout(g)?.footprint)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn group(i: u32, d: u32) -> Gm200GrGeometry {
        let ip = round_up(i, BLOCK_ALIGNMENT).unwrap();
        let dp = round_up(d, BLOCK_ALIGNMENT).unwrap();
        Gm200GrGeometry {
            boot_bytes: 256,
            instruction_bytes: i,
            instruction_padded_bytes: ip,
            data_bytes: d,
            data_padded_bytes: dp,
            aligned_image_bytes: 256 + ip + dp,
        }
    }
    #[test]
    fn gm200_wpr_footprint_bounds_and_real_geometry() {
        let g = Gm200GraphicsGeometry {
            fecs: group(16271, 1968),
            gpccs: group(9768, 2056),
        };
        let p = inspect_gm200_wpr_footprint(g).unwrap();
        assert_eq!(
            p,
            Gm200WprFootprint {
                used_bytes: 37376,
                reserved_bytes: 262144
            }
        );
        let layout = inspect_gm200_wpr_layout(g).unwrap();
        assert_eq!(layout.header_table, Gm200WprRange { start: 0, end: 220 });
        assert_eq!(
            layout.fecs.lsb_header,
            Gm200WprRange {
                start: 256,
                end: 380
            }
        );
        assert_eq!(
            layout.fecs.image,
            Gm200WprRange {
                start: 4096,
                end: 22784
            }
        );
        assert_eq!(
            layout.fecs.boot,
            Gm200WprRange {
                start: 4096,
                end: 4352
            }
        );
        assert_eq!(
            layout.fecs.instructions,
            Gm200WprRange {
                start: 4352,
                end: 20736
            }
        );
        assert_eq!(
            layout.fecs.data,
            Gm200WprRange {
                start: 20736,
                end: 22784
            }
        );
        assert_eq!(
            layout.fecs.boot_descriptor_storage,
            Gm200WprRange {
                start: 22784,
                end: 23040
            }
        );
        assert_eq!(
            layout.gpccs.lsb_header,
            Gm200WprRange {
                start: 23040,
                end: 23164
            }
        );
        assert_eq!(
            layout.gpccs.image,
            Gm200WprRange {
                start: 24576,
                end: 37120
            }
        );
        assert_eq!(
            layout.gpccs.boot,
            Gm200WprRange {
                start: 24576,
                end: 24832
            }
        );
        assert_eq!(
            layout.gpccs.instructions,
            Gm200WprRange {
                start: 24832,
                end: 34816
            }
        );
        assert_eq!(
            layout.gpccs.data,
            Gm200WprRange {
                start: 34816,
                end: 37120
            }
        );
        assert_eq!(
            layout.gpccs.boot_descriptor_storage,
            Gm200WprRange {
                start: 37120,
                end: 37376
            }
        );
        let mut invalid = g;
        invalid.fecs.instruction_padded_bytes -= 256;
        assert_eq!(inspect_gm200_wpr_footprint(invalid), Err(INVALID));
        invalid = g;
        invalid.gpccs.boot_bytes = u32::MAX;
        assert_eq!(inspect_gm200_wpr_footprint(invalid), Err(INVALID));
        invalid = g;
        invalid.gpccs.aligned_image_bytes = 1;
        assert_eq!(inspect_gm200_wpr_footprint(invalid), Err(INVALID));
    }
}
