use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=resources/skysurf.manifest");
    println!("cargo:rerun-if-changed=resources/skysurf.rc");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let rc_path = manifest_dir.join("resources").join("skysurf.rc");

    if target_env == "gnu" {
        println!("cargo:rerun-if-env-changed=WINDRES");
        let obj_path = out_dir.join("skysurf_res.o");
        let windres =
            env::var("WINDRES").unwrap_or_else(|_| "x86_64-w64-mingw32-windres".to_string());
        match Command::new(&windres)
            .arg(&rc_path)
            .arg("-O")
            .arg("coff")
            .arg("-o")
            .arg(&obj_path)
            .status()
        {
            Ok(status) if status.success() => {
                println!("cargo:rustc-link-arg={}", obj_path.display());
            }
            _ => {
                println!("cargo:warning=Could not run {windres}; Windows manifest will rely on runtime SetProcessDpiAwarenessContext");
            }
        }
    } else if target_env == "msvc" {
        let manifest_path = manifest_dir.join("resources").join("skysurf.manifest");
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
    }
}
