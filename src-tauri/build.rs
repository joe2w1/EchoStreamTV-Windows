use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=resources/libmpv-2.dll");

    if let (Ok(manifest_dir), Ok(out_dir)) = (env::var("CARGO_MANIFEST_DIR"), env::var("OUT_DIR")) {
        let src = PathBuf::from(manifest_dir)
            .join("resources")
            .join("libmpv-2.dll");
        if src.exists() {
            if let Some(profile_dir) = PathBuf::from(out_dir).ancestors().nth(3) {
                let dst = profile_dir.join("libmpv-2.dll");
                let needs_copy = match (fs::metadata(&src), fs::metadata(&dst)) {
                    (Ok(src_meta), Ok(dst_meta)) => src_meta.len() != dst_meta.len(),
                    (Ok(_), Err(_)) => true,
                    _ => false,
                };
                if needs_copy {
                    if let Err(err) = fs::copy(&src, &dst) {
                        println!(
                            "cargo:warning=Failed to copy {} to {}: {}",
                            src.display(),
                            dst.display(),
                            err
                        );
                    }
                }
            }
        }
    }

    tauri_build::build();
}
