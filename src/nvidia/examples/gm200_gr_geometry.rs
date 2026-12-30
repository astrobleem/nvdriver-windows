use nv_win_core::gpu::pre_gsp::gm200_acr_metadata::{
    Gm200GrComponents, inspect_gm200_graphics_geometry, prepare_gm200_graphics_images,
};
use nv_win_core::gpu::pre_gsp::gm200_wpr_geometry::inspect_gm200_wpr_layout;
fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 8 {
        eprintln!(
            "usage: gm200_gr_geometry FECS_BL FECS_INST FECS_DATA FECS_SIG GPCCS_BL GPCCS_INST GPCCS_DATA GPCCS_SIG"
        );
        std::process::exit(2);
    }
    let data: Vec<_> = args
        .iter()
        .map(|p| std::fs::read(p).expect("component input"))
        .collect();
    let group = |i: usize| Gm200GrComponents {
        bootloader: &data[i],
        instructions: &data[i + 1],
        data: &data[i + 2],
        signature: &data[i + 3],
    };
    match inspect_gm200_graphics_geometry(group(0), group(4)) {
        Ok(g) => {
            println!("{g:?}");
            let mut fecs = vec![0xA5; g.fecs.aligned_image_bytes as usize];
            let mut gpccs = vec![0xA5; g.gpccs.aligned_image_bytes as usize];
            assert_eq!(prepare_gm200_graphics_images(group(0), group(4), &mut fecs, &mut gpccs).unwrap(), g);
            // Independent exact-component witness for the published direct-offset files.
            for (image, i, gg) in [(&fecs, 0, g.fecs), (&gpccs, 4, g.gpccs)] {
                let code_start = gg.boot_bytes as usize;
                let data_start = code_start + gg.instruction_padded_bytes as usize;
                let bl_offset = u32::from_le_bytes(data[i][16..20].try_into().unwrap()) as usize;
                assert_eq!(image[..code_start], data[i][bl_offset..bl_offset + code_start]);
                assert_eq!(image[code_start..code_start+data[i+1].len()], data[i+1]);
                assert!(image[code_start+data[i+1].len()..data_start].iter().all(|&b| b == 0));
                assert_eq!(image[data_start..data_start+data[i+2].len()], data[i+2]);
                assert!(image[data_start+data[i+2].len()..].iter().all(|&b| b == 0));
            }
            println!("Host images verified byte-for-byte: FECS {} bytes, GPCCS {} bytes; padding zero.", fecs.len(), gpccs.len());
            match inspect_gm200_wpr_layout(g) {
                Ok(layout) => println!("{layout:?}"),
                Err(e) => {
                    eprintln!("invalid protected-region footprint: {e:?}");
                    std::process::exit(1);
                }
            }
        }
        Err(e) => {
            eprintln!("invalid group metadata: {e:?}");
            std::process::exit(1);
        }
    }
}
