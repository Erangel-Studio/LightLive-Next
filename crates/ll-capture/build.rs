use std::{env, path::PathBuf, process::Command};
fn main() {
    println!("cargo:rerun-if-changed=native/mac_sck.m");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let object = out.join("mac_sck.o");
    let archive = out.join("libll_sck.a");
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        _ => panic!("unsupported macOS architecture"),
    };
    assert!(Command::new("xcrun")
        .args([
            "--sdk",
            "macosx",
            "clang",
            "-arch",
            arch,
            "-fobjc-arc",
            "-fblocks",
            "-mmacosx-version-min=12.3",
            "-O2",
            "-c",
            "native/mac_sck.m",
            "-o"
        ])
        .arg(&object)
        .status()
        .expect("clang")
        .success());
    assert!(Command::new("xcrun")
        .args(["ar", "rcs"])
        .arg(&archive)
        .arg(&object)
        .status()
        .expect("ar")
        .success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=ll_sck");
    for framework in ["ScreenCaptureKit", "CoreMedia", "CoreVideo", "Foundation"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
