use nv_win_core::gpu::pre_gsp::gm200_gr_tables::{
    GraphicsTable, GraphicsTableRecord, GraphicsTableRole,
};
fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 4 {
        eprintln!("usage: gm200_gr_tables NONCTX CTX BUNDLE METHOD");
        std::process::exit(2);
    }
    for (role, path) in [
        GraphicsTableRole::NonContext,
        GraphicsTableRole::Context,
        GraphicsTableRole::Bundle,
        GraphicsTableRole::Method,
    ]
    .into_iter()
    .zip(args)
    {
        let bytes = std::fs::read(path).expect("table input");
        match GraphicsTable::inspect(role, &bytes) {
            Ok(t) => {
                let nonzero_index = t
                    .records()
                    .filter(|r| matches!(r,GraphicsTableRecord::Context{index,..} if *index!=0))
                    .count();
                println!(
                    "{role:?}: {} records, {} method groups, {} nonzero context indices",
                    t.len(),
                    t.method_groups(),
                    nonzero_index
                );
            }
            Err(e) => {
                eprintln!("{role:?}: invalid table metadata {e:?}");
                std::process::exit(1);
            }
        }
    }
}
