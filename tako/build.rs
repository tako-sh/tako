use std::{env, fs, path::PathBuf};

fn main() {
    // Release jobs bundle the matching architecture's Linux build
    // into the daemon, including on macOS where host binaries are Mach-O.
    println!("cargo:rerun-if-env-changed=TAKO_LINUX_IMAGE_WORKER");
    println!("cargo:rustc-check-cfg=cfg(bundled_image_worker)");
    if let Some(binary) = env::var_os("TAKO_LINUX_IMAGE_WORKER") {
        let binary = PathBuf::from(binary)
            .canonicalize()
            .expect("Linux image worker");
        let mut header = [0u8; 20];
        use std::io::Read;
        fs::File::open(&binary)
            .unwrap()
            .read_exact(&mut header)
            .unwrap();
        let machine = match env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
            "x86_64" => 62,
            "aarch64" => 183,
            _ => panic!("unsupported image worker architecture"),
        };
        assert_eq!(&header[..4], b"\x7fELF", "expected Linux image worker");
        assert_eq!(
            u16::from_le_bytes([header[18], header[19]]),
            machine,
            "wrong image worker architecture"
        );
        println!("cargo:rerun-if-changed={}", binary.display());
        println!("cargo:rustc-env=TAKO_BUNDLED_WORKER={}", binary.display());
        println!("cargo:rustc-cfg=bundled_image_worker");
    }

    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("..");
    let mut assets = Vec::new();
    for (directory, kind) in [
        ("website/docs", "docs"),
        ("sdk/javascript/skills", "skills"),
    ] {
        let directory = root.join(directory).canonicalize().unwrap();
        println!("cargo:rerun-if-changed={}", directory.display());
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            let source = if kind == "skills" {
                path.join("SKILL.md")
            } else {
                path.clone()
            };
            if !source.is_file()
                || source
                    .extension()
                    .is_none_or(|extension| extension != "md" && extension != "mdx")
            {
                continue;
            }
            let name = path.file_stem().unwrap().to_str().unwrap();
            assets.push(format!(
                "({:?}, include_str!({:?}))",
                format!("{kind}/{name}"),
                source
            ));
        }
    }
    assets.sort();
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("agent_assets.rs");
    fs::write(
        output,
        format!(
            "pub const ASSETS: &[(&str, &str)] = &[{}];",
            assets.join(",\n")
        ),
    )
    .unwrap();
}
