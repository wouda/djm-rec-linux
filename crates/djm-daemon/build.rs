use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn find_lib(filename: &str) -> Option<PathBuf> {
    let standard_dirs = [
        PathBuf::from("/usr/lib"),
        PathBuf::from("/usr/lib64"),
        PathBuf::from("/usr/local/lib"),
        PathBuf::from("/usr/lib/x86_64-linux-gnu"),
        PathBuf::from("/usr/lib/aarch64-linux-gnu"),
    ];

    for dir in &standard_dirs {
        let candidate = dir.join(filename);
        if candidate.exists() {
            return Some(candidate);
        }
    }

    // Also inspect any multiarch subdirectories in /usr/lib
    if let Ok(entries) = fs::read_dir("/usr/lib") {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let candidate = path.join(filename);
                if candidate.exists() {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=DJM_STATIC_FLAC");

    let out_dir = env::var("OUT_DIR").expect("OUT_DIR must be set");
    let out_path = Path::new(&out_dir);
    let static_flac = env::var("DJM_STATIC_FLAC").map(|v| v == "1").unwrap_or(false);

    if static_flac {
        let flac_a = find_lib("libFLAC.a").expect(
            "DJM_STATIC_FLAC=1 is set, but libFLAC.a was not found (install libflac-dev)",
        );
        let ogg_a = find_lib("libogg.a").expect(
            "DJM_STATIC_FLAC=1 is set, but libogg.a was not found (install libogg-dev)",
        );

        let _ = fs::remove_file(out_path.join("libflac.so"));
        let flac_link = out_path.join("libflac.a");
        let ogg_link = out_path.join("libogg.a");
        let _ = fs::remove_file(&flac_link);
        let _ = fs::remove_file(&ogg_link);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&flac_a, &flac_link).expect("failed to symlink libflac.a");
            symlink(&ogg_a, &ogg_link).expect("failed to symlink libogg.a");
        }

        println!("cargo:rustc-link-search=native={}", out_dir);
        println!("cargo:rustc-link-lib=static=flac");
        // Place libogg.a after flac-sys's -lflac on the GNU ld command line
        println!("cargo:rustc-link-arg=-Wl,-Bstatic");
        println!("cargo:rustc-link-arg=-l:libogg.a");
        println!("cargo:rustc-link-arg=-Wl,-Bdynamic");
        return;
    }

    let _ = fs::remove_file(out_path.join("libflac.a"));
    if let Some(flac_so) = find_lib("libFLAC.so") {
        let symlink_path = out_path.join("libflac.so");
        let _ = fs::remove_file(&symlink_path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            if symlink(&flac_so, &symlink_path).is_ok() {
                println!("cargo:rustc-link-search=native={}", out_dir);
            }
        }
    }
}
