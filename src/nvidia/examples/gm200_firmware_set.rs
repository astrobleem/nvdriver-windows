use nv_win_core::gpu::pre_gsp::gm200_acr_metadata::Gm200GrComponents;
use nv_win_core::gpu::pre_gsp::gm200_firmware_set::{
    Gm200FirmwareInputs, GM200_PACKAGE_COMPONENTS, inspect_gm200_firmware_set,
};
use std::{io::Read, path::{Path, PathBuf}};

fn package_paths(root: &Path) -> Vec<PathBuf> {
    GM200_PACKAGE_COMPONENTS.iter().map(|(name, _)| {
        let mut path = root.to_path_buf();
        for part in name.to_str().expect("static ASCII component").split('\\') {
            path.push(part);
        }
        path
    }).collect()
}

fn read_component(path: &Path, wanted: u32) -> std::io::Result<Vec<u8>> {
    let f = std::fs::File::open(path)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "component is not a regular file"));
    }
    // Read at most one byte beyond the known length, even if a file
    // changes after metadata inspection.
    let mut bytes = Vec::with_capacity(wanted as usize + 1);
    f.take(u64::from(wanted) + 1).read_to_end(&mut bytes)?;
    if bytes.len() != wanted as usize {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "unexpected component length"));
    }
    Ok(bytes)
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let paths = if args.len() == 2 && args[0] == "--package-dir" {
        package_paths(Path::new(&args[1]))
    } else if args.len() == 15 {
        args.iter().map(PathBuf::from).collect()
    } else {
        eprintln!("usage: gm200_firmware_set --package-dir DIRECTORY");
        eprintln!("   or: gm200_firmware_set ACR_BL ACR_LOAD ACR_UNLOAD FECS_BL FECS_INST FECS_DATA FECS_SIG GPCCS_BL GPCCS_INST GPCCS_DATA GPCCS_SIG NONCTX CTX BUNDLE METHOD");
        std::process::exit(2);
    };
    let files: Vec<_> = paths.iter().zip(GM200_PACKAGE_COMPONENTS)
        .map(|(path, (_, size))| match read_component(path, size) {
            Ok(bytes) => bytes,
            Err(err) => {
                eprintln!("{}: {err}", path.display());
                std::process::exit(1);
            }
        }).collect();
    let group = |i: usize| Gm200GrComponents {
        bootloader: &files[i],
        instructions: &files[i + 1],
        data: &files[i + 2],
        signature: &files[i + 3],
    };
    let input = Gm200FirmwareInputs {
        acr_bootloader: &files[0],
        acr_load: &files[1],
        acr_unload: &files[2],
        fecs: group(3),
        gpccs: group(7),
        noncontext: &files[11],
        context: &files[12],
        bundle: &files[13],
        method: &files[14],
    };
    match inspect_gm200_firmware_set(input) {
        Ok(g) => { println!("{g:?}"); println!("15 components passed source geometry checks; no device access or signature authentication performed."); },
        Err(e) => {
            eprintln!("component preflight failed: {e:?}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_names_are_unique_and_relative() {
        let root = Path::new("package");
        let paths = package_paths(root);
        assert_eq!(paths.len(), 15);
        assert_eq!(paths[0], root.join("gm200").join("acr").join("bl.bin"));
        assert_eq!(paths[14], root.join("gm200").join("gr").join("sw_method_init.bin"));
        for (i, path) in paths.iter().enumerate() {
            assert!(path.starts_with(root));
            assert!(!paths[..i].contains(path));
            assert!(paths[..i].iter().all(|other| other.file_name() != path.file_name()));
        }
    }

    #[test]
    fn rejects_missing_short_long_and_non_file_components() {
        let root = std::env::temp_dir().join(format!(
            "gm200-pkg-fixture-{}-{:?}", std::process::id(), std::thread::current().id()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("test.bin");
        assert_eq!(read_component(&path, 4).unwrap_err().kind(), std::io::ErrorKind::NotFound);
        std::fs::write(&path, [1, 2, 3]).unwrap();
        assert!(read_component(&path, 4).is_err());
        std::fs::write(&path, [1, 2, 3, 4, 5]).unwrap();
        assert!(read_component(&path, 4).is_err());
        std::fs::write(&path, [1, 2, 3, 4]).unwrap();
        assert_eq!(read_component(&path, 4).unwrap(), [1, 2, 3, 4]);
        assert!(read_component(&root, 4).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&root).unwrap();
    }
}
