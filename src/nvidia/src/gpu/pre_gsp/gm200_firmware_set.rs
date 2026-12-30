//! One coherent source-only preflight for the known GM200 firmware bundle.
//! Returning geometry is not evidence of signature verification, GPU ownership,
//! successful initialization or authorization to execute any component.
use super::gm200_acr_metadata::{
    Gm200AcrGeometry, Gm200GrComponents, Gm200GraphicsGeometry, inspect_gm200_acr_geometry,
    inspect_gm200_graphics_geometry,
};
use super::gm200_gr_tables::{GraphicsTable, GraphicsTableRole};
use super::gm200_wpr_geometry::{Gm200WprFootprint, inspect_gm200_wpr_footprint};
use nv_win_abi::NvStatus;

/// Fixed names and lengths shared by the Windows reader and offline package check.
/// This table is not an authentication receipt.
pub const GM200_PACKAGE_COMPONENTS: [(&core::ffi::CStr, u32); 15] = [
    (c"gm200\\acr\\bl.bin", 832),
    (c"gm200\\acr\\ucode_load.bin", 10144),
    (c"gm200\\acr\\ucode_unload.bin", 1440),
    (c"gm200\\gr\\fecs_bl.bin", 576),
    (c"gm200\\gr\\fecs_inst.bin", 16271),
    (c"gm200\\gr\\fecs_data.bin", 1968),
    (c"gm200\\gr\\fecs_sig.bin", 76),
    (c"gm200\\gr\\gpccs_bl.bin", 576),
    (c"gm200\\gr\\gpccs_inst.bin", 9768),
    (c"gm200\\gr\\gpccs_data.bin", 2056),
    (c"gm200\\gr\\gpccs_sig.bin", 76),
    (c"gm200\\gr\\sw_nonctx.bin", 1440),
    (c"gm200\\gr\\sw_ctx.bin", 5592),
    (c"gm200\\gr\\sw_bundle_init.bin", 7616),
    (c"gm200\\gr\\sw_method_init.bin", 10800),
];

pub struct Gm200FirmwareInputs<'a> {
    pub acr_bootloader: &'a [u8],
    pub acr_load: &'a [u8],
    pub acr_unload: &'a [u8],
    pub fecs: Gm200GrComponents<'a>,
    pub gpccs: Gm200GrComponents<'a>,
    pub noncontext: &'a [u8],
    pub context: &'a [u8],
    pub bundle: &'a [u8],
    pub method: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gm200InputStage {
    Acr,
    Graphics,
    Footprint,
    NonContext,
    Context,
    Bundle,
    Method,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200InputError {
    pub stage: Gm200InputStage,
    pub status: NvStatus,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200FirmwareGeometry {
    pub acr: Gm200AcrGeometry,
    pub graphics: Gm200GraphicsGeometry,
    pub footprint: Gm200WprFootprint,
    pub noncontext_records: usize,
    pub context_records: usize,
    pub bundle_records: usize,
    pub method_records: usize,
    pub method_groups: usize,
}

fn check<T>(stage: Gm200InputStage, result: Result<T, NvStatus>) -> Result<T, Gm200InputError> {
    result.map_err(|status| Gm200InputError { stage, status })
}

/// The result exists only when all fifteen distinct inputs pass their source
/// geometry checks. No component can silently substitute for a missing one.
pub fn inspect_gm200_firmware_set(
    input: Gm200FirmwareInputs<'_>,
) -> Result<Gm200FirmwareGeometry, Gm200InputError> {
    use Gm200InputStage as S;
    // Lock the supported direct-offset bundle revision to the component role.
    // Equal-sized payloads are still not authenticated by these length checks.
    if [
        input.acr_bootloader.len(),
        input.acr_load.len(),
        input.acr_unload.len(),
    ] != [832, 10144, 1440]
    {
        return Err(Gm200InputError {
            stage: S::Acr,
            status: NvStatus::INVALID_ARGUMENT,
        });
    }
    let gr_sizes = |g: &Gm200GrComponents<'_>| {
        [
            g.bootloader.len(),
            g.instructions.len(),
            g.data.len(),
            g.signature.len(),
        ]
    };
    if gr_sizes(&input.fecs) != [576, 16271, 1968, 76]
        || gr_sizes(&input.gpccs) != [576, 9768, 2056, 76]
    {
        return Err(Gm200InputError {
            stage: S::Graphics,
            status: NvStatus::INVALID_ARGUMENT,
        });
    }
    let acr = check(
        S::Acr,
        inspect_gm200_acr_geometry(input.acr_bootloader, input.acr_load, input.acr_unload),
    )?;
    let graphics = check(
        S::Graphics,
        inspect_gm200_graphics_geometry(input.fecs, input.gpccs),
    )?;
    let footprint = check(S::Footprint, inspect_gm200_wpr_footprint(graphics))?;
    let nc = check(
        S::NonContext,
        GraphicsTable::inspect(GraphicsTableRole::NonContext, input.noncontext),
    )?;
    let ctx = check(
        S::Context,
        GraphicsTable::inspect(GraphicsTableRole::Context, input.context),
    )?;
    let bundle = check(
        S::Bundle,
        GraphicsTable::inspect(GraphicsTableRole::Bundle, input.bundle),
    )?;
    let method = check(
        S::Method,
        GraphicsTable::inspect(GraphicsTableRole::Method, input.method),
    )?;
    Ok(Gm200FirmwareGeometry {
        acr,
        graphics,
        footprint,
        noncontext_records: nc.len(),
        context_records: ctx.len(),
        bundle_records: bundle.len(),
        method_records: method.len(),
        method_groups: method.method_groups(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gm200_firmware_set_rejects_absent_acr_before_any_result() {
        let empty_group = || Gm200GrComponents {
            bootloader: &[],
            instructions: &[],
            data: &[],
            signature: &[],
        };
        let empty = Gm200FirmwareInputs {
            acr_bootloader: &[],
            acr_load: &[],
            acr_unload: &[],
            fecs: empty_group(),
            gpccs: empty_group(),
            noncontext: &[],
            context: &[],
            bundle: &[],
            method: &[],
        };
        assert_eq!(
            inspect_gm200_firmware_set(empty),
            Err(Gm200InputError {
                stage: Gm200InputStage::Acr,
                status: NvStatus::INVALID_ARGUMENT
            })
        );
    }
}
