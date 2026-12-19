use std::{env, path::PathBuf, process::Command};

fn main() {
    for path in [
        "src/macos.m",
        "src/clocks.m",
        "src/terminal",
        "Package.swift",
        "Package.resolved",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    cc::Build::new()
        .file("src/macos.m")
        .file("src/clocks.m")
        .flag("-fobjc-arc")
        .compile("macos");
    println!("cargo:rustc-link-lib=framework=IOKit");
    println!("cargo:rustc-link-arg=-Wl,-weak-lIOReport");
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
        .args(
            [
                "-Osize",
                "-Xfrontend",
                "-disable-reflection-metadata",
                "-Xfrontend",
                "-conditional-runtime-records",
                "-file-prefix-map",
                &format!("{}=~", env::var("HOME").unwrap()),
            ]
            .into_iter()
            .flat_map(|arg| ["-Xswiftc", arg]),
        )
        .status()
        .expect("Swift 6.2 or newer is required to build Raster");
    assert!(status.success(), "Swift terminal build failed");
    println!("cargo:rustc-link-search=native={}/release", swift.display());
    println!("cargo:rustc-link-lib=static=RasterTerminal");
    // Rust skips Clang's default libraries. The macOS availability check needs its runtime.
    for arg in ["-print-file-name=lib/swift/macosx", "-print-runtime-dir"] {
        let path = Command::new("xcrun").args(["clang", arg]).output().unwrap();
        assert!(path.status.success(), "Could not locate the Xcode runtime");
        println!(
            "cargo:rustc-link-search=native={}",
            String::from_utf8(path.stdout).unwrap().trim()
        );
    }
    println!("cargo:rustc-link-lib=static=clang_rt.osx");
    println!("cargo:rustc-link-search=native=/usr/lib/swift");
    println!("cargo:rustc-link-arg=-Wl,-no_exported_symbols,-rpath,/usr/lib/swift");
}
