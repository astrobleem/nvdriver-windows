use nv_win_core::gpu::pre_gsp::gm200_acr_metadata::inspect_gm200_acr_geometry;
fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 3 {
        eprintln!("usage: gm200_acr_geometry BOOT LOAD UNLOAD");
        std::process::exit(2);
    }
    let inputs: Vec<_> = args
        .iter()
        .map(|p| std::fs::read(p).expect("component input"))
        .collect();
    match inspect_gm200_acr_geometry(&inputs[0], &inputs[1], &inputs[2]) {
        Ok(g) => println!("{g:?}"),
        Err(e) => {
            eprintln!("invalid component metadata: {e:?}");
            std::process::exit(1);
        }
    }
}
