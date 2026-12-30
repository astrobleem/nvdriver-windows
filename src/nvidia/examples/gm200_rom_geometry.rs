//! Offline source-only inspection of an owner-supplied M40 PCI ROM image.
//! No device access; no payloads are printed, extracted, or executed.
use nv_win_core::gpu::pre_gsp::gm200_devinit::{
    with_validated_expansion_rom, MAX_EXPANSION_ROM_INPUT,
};
use std::{env, fs, io, process::ExitCode};

fn run() -> Result<(), String> {
    let mut args = env::args_os().skip(1);
    let file = args
        .next()
        .ok_or("usage: gm200_rom_geometry ROM [PCI-image-offset-bytes]")?;
    // Some dump containers have a header. The caller must select the exact
    // PCI image start explicitly; never search for a permissive candidate.
    let offset = match args.next() {
        Some(n) => n
            .to_str()
            .ok_or("non-UTF-8 offset")?
            .parse::<usize>()
            .map_err(|_| "invalid offset")?,
        None => 0,
    };
    if args.next().is_some() {
        return Err("too many arguments".into());
    }
    let data = fs::read(file).map_err(|e| e.to_string())?;
    let image = data.get(offset..).ok_or("offset exceeds input")?;
    let mut scratch = vec![0u8; MAX_EXPANSION_ROM_INPUT];
    let result = with_validated_expansion_rom(
        &mut scratch,
        |at, dst| {
            let at = at as usize;
            let end = at
                .checked_add(dst.len())
                .ok_or(io::ErrorKind::InvalidData)?;
            dst.copy_from_slice(image.get(at..end).ok_or(io::ErrorKind::UnexpectedEof)?);
            Ok::<usize, io::ErrorKind>(dst.len())
        },
        |rom| {
            if !rom.matches_legacy_pci_identity(0x10de, 0x17fd) {
                return Err("PCI ROM is not Tesla M40 (10de:17fd)".into());
            }
            let g = rom
                .source_geometry()
                .map_err(|e| format!("unsupported source geometry: {e:?}"))?;
            let m = rom.metadata();
            println!(
                "PCI 10de:17fd; declared image extent: {} bytes",
                rom.extent_bytes()
            );
            println!(
                "DEVINIT descriptor: directory {}, version {}",
                g.application.directory_version, g.application.descriptor_version
            );
            println!(
                "Boot/code/data: {}/{}/{} bytes",
                g.application.boot_bytes, g.application.code_bytes, g.application.data_bytes
            );
            println!(
                "Boot/code transfer: {}/{} bytes ({} instruction zero-tail bytes)",
                g.boot_transfer_bytes, g.code_transfer_bytes, g.instruction_zero_tail_bytes
            );
            println!(
                "Minimum IMEM end: {} bytes; initial DMEM end: {} bytes",
                g.required_imem_end, g.initial_dmem_end
            );
            println!(
                "Table/script lengths: {}/{} bytes (word transfers {}/{})",
                m.devinit_tables.byte_length,
                m.boot_scripts.byte_length,
                g.table_word_bytes,
                g.script_word_bytes
            );
            let board = rom
                .projected_board_geometry()
                .map_err(|e| format!("invalid projected board arguments: {e:?}"))?;
            println!(
                "Projected DMEM table range: {}..{}; scripts: {}..{}",
                board.table_start, board.table_end, board.scripts_start, board.scripts_end
            );
            println!(
                "Projected minimum total DMEM end: {} bytes",
                board.required_dmem_end
            );
            println!("Static source geometry accepted; device capacities, destination readback and cold startup NOT verified.");
            Ok::<(), String>(())
        },
    );
    if scratch.iter().any(|b| *b != 0) {
        return Err("ROM scratch was not cleared".into());
    }
    result.map_err(|e| format!("ROM inspection failed: {e:?}"))?
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
