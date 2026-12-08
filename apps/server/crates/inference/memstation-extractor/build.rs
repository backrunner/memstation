//! Links Apple Clang's `clang_rt.osx` runtime archive on macOS targets so that
//! `ort-sys`'s prebuilt static ONNX Runtime CoreML provider resolves
//! `___isPlatformVersionAtLeast` cleanly under thin-LTO release builds.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=CC");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    let cc = std::env::var("CC").unwrap_or_else(|_| "clang".to_string());
    let Ok(output) = Command::new(&cc).arg("--print-resource-dir").output() else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let resource_dir = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if resource_dir.is_empty() {
        return;
    }

    let darwin_lib_dir = PathBuf::from(&resource_dir).join("lib").join("darwin");
    if darwin_lib_dir.join("libclang_rt.osx.a").is_file() {
        println!(
            "cargo:rustc-link-search=native={}",
            darwin_lib_dir.display()
        );
        println!("cargo:rustc-link-lib=static=clang_rt.osx");
    }
}
