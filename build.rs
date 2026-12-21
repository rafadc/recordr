// Embed Info.plist so macOS shows the Audio Capture permission prompt for process taps,
// and build swift/Transcriber.swift (SpeechAnalyzer has no Objective-C API) into a static lib.
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=Info.plist");
    println!("cargo:rerun-if-changed=swift/Transcriber.swift");
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    println!(
        "cargo:rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,{}",
        dir.join("Info.plist").display()
    );

    let out = std::env::var("OUT_DIR").unwrap();
    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "aarch64" => "arm64",
        a => a,
    }
    .to_string();
    let ok = Command::new("xcrun")
        .args([
            "swiftc",
            "-parse-as-library",
            "-emit-library",
            "-static",
            "-O",
        ])
        .args(["-swift-version", "5", "-module-name", "transcriber"])
        .args(["-target", &format!("{arch}-apple-macos14.2")])
        .arg(dir.join("swift/Transcriber.swift"))
        .arg("-o")
        .arg(format!("{out}/libtranscriber.a"))
        .status()
        .expect("xcrun swiftc")
        .success();
    assert!(ok, "swiftc failed");
    println!("cargo:rustc-link-search=native={out}");
    println!("cargo:rustc-link-lib=static=transcriber");
    // The Swift runtime ships with macOS; link against the toolchain's copy, load the system's.
    let swiftc = Command::new("xcrun")
        .args(["--find", "swiftc"])
        .output()
        .unwrap();
    let swiftc = String::from_utf8(swiftc.stdout).unwrap();
    let toolchain = std::path::Path::new(swiftc.trim())
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    println!(
        "cargo:rustc-link-search=native={}",
        toolchain.join("lib/swift/macosx").display()
    );
    let sdk = Command::new("xcrun")
        .args(["--show-sdk-path"])
        .output()
        .unwrap();
    let sdk = String::from_utf8(sdk.stdout).unwrap();
    println!(
        "cargo:rustc-link-search=native={}/usr/lib/swift",
        sdk.trim()
    );
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
}
