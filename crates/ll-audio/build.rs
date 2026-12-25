use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=native/mac_audio.m");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        other => panic!("unsupported macOS architecture: {other:?}"),
    };
    let sdk = Command::new("xcrun")
        .args(["--sdk", "macosx", "--show-sdk-path"])
        .output()
        .expect("query macOS SDK");
    assert!(sdk.status.success(), "xcrun could not resolve macOS SDK");
    let sdk = String::from_utf8(sdk.stdout).expect("SDK path");
    let object = out.join("mac_audio.o");
    let archive = out.join("libll_mac_audio.a");
    let deployment = env::var("MACOSX_DEPLOYMENT_TARGET").unwrap_or_else(|_| "12.3".into());
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    let status = Command::new("xcrun")
        .args([
            "--sdk",
            "macosx",
            "clang",
            "-c",
            "-fobjc-arc",
            "-fblocks",
            "-O2",
            "-arch",
            arch,
            "-isysroot",
            sdk.trim(),
        ])
        .arg(format!("-mmacosx-version-min={deployment}"))
        .args(["native/mac_audio.m", "-o"])
        .arg(&object)
        .status()
        .expect("compile macOS audio");
    assert!(status.success(), "macOS audio bridge failed to compile");
    let status = Command::new("xcrun")
        .args(["--sdk", "macosx", "ar", "crs"])
        .arg(&archive)
        .arg(&object)
        .status()
        .expect("archive macOS audio");
    assert!(status.success(), "macOS audio bridge archive failed");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=ll_mac_audio");
    for name in [
        "Foundation",
        "AppKit",
        "AVFoundation",
        "AudioToolbox",
        "CoreAudio",
        "CoreMedia",
        "ScreenCaptureKit",
    ] {
        println!("cargo:rustc-link-lib=framework={name}");
    }
}
