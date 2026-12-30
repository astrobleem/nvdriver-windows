//! Read-only geometry for the legacy NVIDIA GM200 ACR boot/load/unload
//! components described by Nouveau v6.12 nvfw/{fw,hs}.h and falcon/fw.c.
//! Only the published direct-offset envelope is supported here. No signature
//! bytes, firmware modification, device writes, or execution are exposed.
//! A valid geometry is not proof of authenticity or permission to launch.
use nv_win_abi::NvStatus;

const DIRECT_MAGIC: u32 = 0x3b1d_14f0;
const INVALID: NvStatus = NvStatus::INVALID_ARGUMENT;
const MAX_COMPONENT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200AcrBootGeometry {
    pub code_bytes: u32,
    pub data_bytes: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200AcrImageGeometry {
    pub image_bytes: u32,
    pub nonsecure_code_bytes: u32,
    pub secure_code_bytes: u32,
    pub data_bytes: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200AcrGeometry {
    pub boot: Gm200AcrBootGeometry,
    pub load: Gm200AcrImageGeometry,
    pub unload: Gm200AcrImageGeometry,
}

fn word(bytes: &[u8], offset: u32) -> Result<u32, NvStatus> {
    let offset = usize::try_from(offset).map_err(|_| INVALID)?;
    let end = offset.checked_add(4).ok_or(INVALID)?;
    let value = bytes.get(offset..end).ok_or(INVALID)?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn extent(start: u32, size: u32, limit: u32) -> Result<(u32, u32), NvStatus> {
    if size == 0 || start & 3 != 0 {
        return Err(INVALID);
    }
    let end = start
        .checked_add(size)
        .filter(|&end| end <= limit)
        .ok_or(INVALID)?;
    Ok((start, end))
}

fn disjoint(a: (u32, u32), b: (u32, u32)) -> bool {
    a.1 <= b.0 || b.1 <= a.0
}

struct Envelope {
    header: u32,
    data: u32,
    image_bytes: u32,
}

fn envelope(bytes: &[u8], header_bytes: u32) -> Result<Envelope, NvStatus> {
    if bytes.len() < 24 || bytes.len() > MAX_COMPONENT_BYTES {
        return Err(INVALID);
    }
    if word(bytes, 0)? != DIRECT_MAGIC || word(bytes, 4)? != 1 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let actual = u32::try_from(bytes.len()).map_err(|_| INVALID)?;
    let declared = word(bytes, 8)?;
    // The released v1 GM200 envelopes use a zero legacy bin_size field.
    if declared != 0 && declared != actual {
        return Err(INVALID);
    }
    let header = word(bytes, 12)?;
    let data = word(bytes, 16)?;
    let image_bytes = word(bytes, 20)?;
    if header < 24 || data < header || extent(data, image_bytes, actual)?.1 != actual {
        return Err(INVALID);
    }
    extent(header, header_bytes, data)?;
    Ok(Envelope {
        header,
        data,
        image_bytes,
    })
}

fn boot(bytes: &[u8]) -> Result<Gm200AcrBootGeometry, NvStatus> {
    let e = envelope(bytes, 24)?;
    let code_off = word(bytes, e.header + 8)?;
    let code_bytes = word(bytes, e.header + 12)?;
    let data_off = word(bytes, e.header + 16)?;
    let data_bytes = word(bytes, e.header + 20)?;
    let code = extent(code_off, code_bytes, e.image_bytes)?;
    let data = extent(data_off, data_bytes, e.image_bytes)?;
    if !disjoint(code, data) {
        return Err(INVALID);
    }
    Ok(Gm200AcrBootGeometry {
        code_bytes,
        data_bytes,
    })
}

fn hs(bytes: &[u8]) -> Result<Gm200AcrImageGeometry, NvStatus> {
    let e = envelope(bytes, 32)?;
    let header_end = e.header + 32;
    let debug = extent(word(bytes, e.header)?, word(bytes, e.header + 4)?, e.data)?;
    let production = extent(
        word(bytes, e.header + 8)?,
        word(bytes, e.header + 12)?,
        e.data,
    )?;
    let load_header = word(bytes, e.header + 24)?;
    let load_size = word(bytes, e.header + 28)?;
    let load = extent(load_header, load_size, e.data)?;
    if load_size < 28
        || debug.0 < header_end
        || production.0 < header_end
        || load.0 < header_end
        || !disjoint(debug, production)
        || !disjoint(debug, load)
        || !disjoint(production, load)
    {
        return Err(INVALID);
    }
    // This parser supports the single-app GM200 package, not alternate formats.
    if word(bytes, load_header + 16)? != 1 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let nonsecure_code_bytes = word(bytes, load_header + 4)?;
    let secure_code_bytes = word(bytes, load_header + 24)?;
    let data_bytes = word(bytes, load_header + 12)?;
    let nonsecure = extent(
        word(bytes, load_header)?,
        nonsecure_code_bytes,
        e.image_bytes,
    )?;
    let secure = extent(
        word(bytes, load_header + 20)?,
        secure_code_bytes,
        e.image_bytes,
    )?;
    let data = extent(word(bytes, load_header + 8)?, data_bytes, e.image_bytes)?;
    if !disjoint(nonsecure, secure) || !disjoint(nonsecure, data) || !disjoint(secure, data) {
        return Err(INVALID);
    }
    Ok(Gm200AcrImageGeometry {
        image_bytes: e.image_bytes,
        nonsecure_code_bytes,
        secure_code_bytes,
        data_bytes,
    })
}

pub fn inspect_gm200_acr_geometry(
    bootloader: &[u8],
    load: &[u8],
    unload: &[u8],
) -> Result<Gm200AcrGeometry, NvStatus> {
    Ok(Gm200AcrGeometry {
        boot: boot(bootloader)?,
        load: hs(load)?,
        unload: hs(unload)?,
    })
}

/// Read-only geometry of one genuine graphics firmware component group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200GrGeometry {
    pub boot_bytes: u32,
    pub instruction_bytes: u32,
    pub instruction_padded_bytes: u32,
    pub data_bytes: u32,
    pub data_padded_bytes: u32,
    pub aligned_image_bytes: u32,
}

/// All four independent inputs are required. None is copied or executed by
/// this parser. The signature header binds the intended Falcon ID but does
/// not cryptographically authenticate any payload.
#[derive(Clone, Copy)]
pub struct Gm200GrComponents<'a> {
    pub bootloader: &'a [u8],
    pub instructions: &'a [u8],
    pub data: &'a [u8],
    pub signature: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200GraphicsGeometry {
    pub fecs: Gm200GrGeometry,
    pub gpccs: Gm200GrGeometry,
}

fn align_component(bytes: u32) -> Result<u32, NvStatus> {
    if bytes == 0 || bytes as usize > MAX_COMPONENT_BYTES {
        return Err(INVALID);
    }
    Ok(bytes.checked_add(255).ok_or(INVALID)? & !255)
}

fn graphics_group(
    parts: Gm200GrComponents<'_>,
    expected_falcon: u32,
) -> Result<Gm200GrGeometry, NvStatus> {
    // Nouveau v6.12 nvfw/acr.h lsf_signature: 64 opaque bytes, then two
    // presence flags and Falcon ID. Only these three metadata words are read.
    if parts.signature.len() != 76
        || word(parts.signature, 64)? != 1
        || word(parts.signature, 68)? > 1
        || word(parts.signature, 72)? != expected_falcon
    {
        return Err(INVALID);
    }
    let e = envelope(parts.bootloader, 24)?;
    let code_off = word(parts.bootloader, e.header + 8)?;
    let code_bytes = word(parts.bootloader, e.header + 12)?;
    let desc = boot(parts.bootloader)?;
    let boot_bytes = align_component(desc.code_bytes)?;
    // The released GM200 graphics loader reads the bootloader from the
    // image base. Reject alternative layout and short padding instead of
    // assuming an opaque input has trailing bytes.
    if code_off != 0 || code_bytes == 0 || boot_bytes > e.image_bytes {
        return Err(INVALID);
    }
    let instruction_bytes = u32::try_from(parts.instructions.len()).map_err(|_| INVALID)?;
    let data_bytes = u32::try_from(parts.data.len()).map_err(|_| INVALID)?;
    let instruction_padded_bytes = align_component(instruction_bytes)?;
    let data_padded_bytes = align_component(data_bytes)?;
    let aligned_image_bytes = boot_bytes
        .checked_add(instruction_padded_bytes)
        .and_then(|n| n.checked_add(data_padded_bytes))
        .ok_or(INVALID)?;
    if aligned_image_bytes as usize > MAX_COMPONENT_BYTES {
        return Err(INVALID);
    }
    Ok(Gm200GrGeometry {
        boot_bytes,
        instruction_bytes,
        instruction_padded_bytes,
        data_bytes,
        data_padded_bytes,
        aligned_image_bytes,
    })
}

/// FECS and GPCCS source geometry from the actual separate GM200 graphics
/// components. Neither an ACR authorization receipt nor runtime readiness
/// follows from a valid result.
pub fn inspect_gm200_graphics_geometry(
    fecs: Gm200GrComponents<'_>,
    gpccs: Gm200GrComponents<'_>,
) -> Result<Gm200GraphicsGeometry, NvStatus> {
    Ok(Gm200GraphicsGeometry {
        fecs: graphics_group(fecs, 2)?,
        gpccs: graphics_group(gpccs, 3)?,
    })
}

/// Prepare two ordinary host-memory ucode images from the original vendor
/// components. The exact-sized caller buffers are unchanged on rejection.
/// No signature bytes are altered, no protected-region header or GPU address
/// is created, and this is not authentication or an executable launch receipt.
pub fn prepare_gm200_graphics_images(
    fecs: Gm200GrComponents<'_>,
    gpccs: Gm200GrComponents<'_>,
    fecs_out: &mut [u8],
    gpccs_out: &mut [u8],
) -> Result<Gm200GraphicsGeometry, NvStatus> {
    let g = inspect_gm200_graphics_geometry(fecs, gpccs)?;
    if fecs_out.len() != g.fecs.aligned_image_bytes as usize
        || gpccs_out.len() != g.gpccs.aligned_image_bytes as usize
    {
        return Err(INVALID);
    }
    // Legacy direct-offset source layout, with the vendor's aligned
    // bootloader bytes preserved exactly. Validate both before either copy.
    let fecs_boot = graphics_boot_bytes(fecs.bootloader, g.fecs)?;
    let gpccs_boot = graphics_boot_bytes(gpccs.bootloader, g.gpccs)?;
    copy_graphics_image(fecs_out, fecs_boot, fecs, g.fecs);
    copy_graphics_image(gpccs_out, gpccs_boot, gpccs, g.gpccs);
    Ok(g)
}

fn graphics_boot_bytes(
    file: &[u8],
    geometry: Gm200GrGeometry,
) -> Result<&[u8], NvStatus> {
    let e = envelope(file, 24)?;
    let end = e.data.checked_add(geometry.boot_bytes).ok_or(INVALID)?;
    file.get(e.data as usize..end as usize).ok_or(INVALID)
}

fn copy_graphics_image(
    out: &mut [u8],
    boot: &[u8],
    parts: Gm200GrComponents<'_>,
    g: Gm200GrGeometry,
) {
    let (prefix, app) = out.split_at_mut(g.boot_bytes as usize);
    let (code, data) = app.split_at_mut(g.instruction_padded_bytes as usize);
    prefix.copy_from_slice(boot);
    code.fill(0);
    data.fill(0);
    code[..parts.instructions.len()].copy_from_slice(parts.instructions);
    data[..parts.data.len()].copy_from_slice(parts.data);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn set(b: &mut [u8], off: usize, words: &[u32]) {
        for (i, w) in words.iter().enumerate() {
            b[off + i * 4..off + i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
    }
    fn component() -> [u8; 352] {
        let mut b = [0; 352];
        set(&mut b, 0, &[DIRECT_MAGIC, 1, 0, 32, 160, 192]);
        set(&mut b, 32, &[64, 16, 80, 16, 0, 0, 96, 36]);
        set(&mut b, 96, &[0, 32, 128, 64, 1, 32, 96, 0, 0]);
        b
    }
    #[test]
    fn gm200_acr_metadata_rejects_incomplete_and_overlapping_components() {
        let mut bl = [0; 160];
        set(&mut bl, 0, &[DIRECT_MAGIC, 1, 0, 32, 64, 96]);
        set(&mut bl, 32, &[0, 0, 0, 64, 64, 32]);
        let good = component();
        assert_eq!(
            inspect_gm200_acr_geometry(&bl, &good, &good)
                .unwrap()
                .load
                .data_bytes,
            64
        );
        assert_eq!(
            inspect_gm200_acr_geometry(&bl, &good[..351], &good),
            Err(INVALID)
        );
        let mut overlap = good;
        set(&mut overlap, 96 + 8, &[124]);
        assert_eq!(
            inspect_gm200_acr_geometry(&bl, &overlap, &good),
            Err(INVALID)
        );
        let mut wrong = good;
        set(&mut wrong, 0, &[0x10de]);
        assert_eq!(
            inspect_gm200_acr_geometry(&bl, &wrong, &good),
            Err(NvStatus::NOT_SUPPORTED)
        );
        let mut bad_header = good;
        set(&mut bad_header, 32 + 24, &[u32::MAX - 3]);
        assert_eq!(
            inspect_gm200_acr_geometry(&bl, &good, &bad_header),
            Err(INVALID)
        );
    }

    #[test]
    fn gm200_graphics_groups_pad_real_lengths_and_reject_wrong_signature_role() {
        let mut bl = [0u8; 576];
        set(&mut bl, 0, &[DIRECT_MAGIC, 1, 0, 32, 64, 512]);
        set(&mut bl, 32, &[92, 0, 0, 256, 256, 256]);
        let mut sig_fecs = [0u8; 76];
        let mut sig_gpccs = [0u8; 76];
        set(&mut sig_fecs, 64, &[1, 1, 2]);
        set(&mut sig_gpccs, 64, &[1, 1, 3]);
        let i = [0u8; 257];
        let d = [0u8; 33];
        let group = |signature| Gm200GrComponents {
            bootloader: &bl,
            instructions: &i,
            data: &d,
            signature,
        };
        let g = inspect_gm200_graphics_geometry(group(&sig_fecs), group(&sig_gpccs)).unwrap();
        assert_eq!(g.fecs.instruction_padded_bytes, 512);
        assert_eq!(g.fecs.data_padded_bytes, 256);
        assert_eq!(g.fecs.aligned_image_bytes, 1024);
        assert_eq!(
            inspect_gm200_graphics_geometry(group(&sig_gpccs), group(&sig_fecs)),
            Err(INVALID)
        );
        assert_eq!(
            inspect_gm200_graphics_geometry(group(&sig_fecs[..75]), group(&sig_gpccs)),
            Err(INVALID)
        );
        let mut absent = sig_fecs;
        set(&mut absent, 64, &[0]);
        assert_eq!(
            inspect_gm200_graphics_geometry(group(&absent), group(&sig_gpccs)),
            Err(INVALID)
        );
    }
    #[test]
    fn gm200_graphics_image_preparation_preserves_bytes_and_rejects_atomically() {
        let mut bl = [0u8; 576];
        set(&mut bl, 0, &[DIRECT_MAGIC, 1, 0, 32, 64, 512]);
        set(&mut bl, 32, &[92, 0, 0, 256, 256, 256]);
        bl[64..320].fill(0x39);
        bl[320..].fill(0x77);
        let mut sig_fecs = [0u8; 76];
        let mut sig_gpccs = [0u8; 76];
        set(&mut sig_fecs, 64, &[1, 1, 2]);
        set(&mut sig_gpccs, 64, &[1, 1, 3]);
        let i = [0x52; 257];
        let d = [0x83; 33];
        let f = Gm200GrComponents {
            bootloader: &bl, instructions: &i, data: &d, signature: &sig_fecs,
        };
        let p = Gm200GrComponents { signature: &sig_gpccs, ..f };
        let mut a = [0xd9; 1024];
        let mut b = [0x8e; 1024];
        assert_eq!(
            prepare_gm200_graphics_images(f, p, &mut a, &mut b[..1023]),
            Err(INVALID)
        );
        assert_eq!(a, [0xd9; 1024]);
        assert_eq!(b, [0x8e; 1024]);
        assert_eq!(
            prepare_gm200_graphics_images(p, f, &mut a, &mut b),
            Err(INVALID)
        );
        assert_eq!(a, [0xd9; 1024]);
        assert_eq!(b, [0x8e; 1024]);
        let g = prepare_gm200_graphics_images(f, p, &mut a, &mut b).unwrap();
        assert_eq!(g.fecs.aligned_image_bytes, 1024);
        for out in [&a, &b] {
            assert_eq!(&out[..256], &bl[64..320]);
            assert_eq!(&out[256..513], &i);
            assert_eq!(&out[513..768], &[0; 255]);
            assert_eq!(&out[768..801], &d);
            assert_eq!(&out[801..], &[0; 223]);
        }
    }

}
