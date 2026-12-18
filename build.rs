use std::{env, path::PathBuf, process::Command};

fn main() {
    for path in [
        "src/macos.m",
        "src/terminal",
        "Package.swift",
        "Package.resolved",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    cc::Build::new()
        .file("src/macos.m")
        .flag("-fobjc-arc")
        .compile("macos");
    println!("cargo:rustc-link-lib=framework=IOKit");
    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=framework=QuartzCore");

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let swift = out.ancestors().nth(4).unwrap().join("swift");
    let status = Command::new("swift")
        .args([
            "build",
            "-c",
            "release",
            "--product",
            "RasterTerminal",
            "--disable-automatic-resolution",
            "--scratch-path",
        ])
        .arg(&swift)
        .args([
            "-Xswiftc",
            "-Osize",
            "-Xswiftc",
            "-file-prefix-map",
            "-Xswiftc",
        ])
        .arg(format!("{}=~", env::var("HOME").unwrap()))
        .status()
        .expect("Swift 6.2 or newer is required to build Raster");
    assert!(status.success(), "Swift terminal build failed");
    println!("cargo:rustc-link-search=native={}/release", swift.display());
    println!("cargo:rustc-link-lib=static=RasterTerminal");
    let compiler = Command::new("xcrun")
        .args(["--find", "swiftc"])
        .output()
        .unwrap();
    let path = PathBuf::from(String::from_utf8(compiler.stdout).unwrap().trim());
    let lib = path.ancestors().nth(2).unwrap().join("lib/swift/macosx");
    println!("cargo:rustc-link-search=native={}", lib.display());
    println!("cargo:rustc-link-search=native=/usr/lib/swift");
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
}
