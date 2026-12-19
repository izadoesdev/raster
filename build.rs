use std::{env, process::Command};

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

    // Build scripts always live under the host target root, even when `--target` is set.
    let exe = env::current_exe().unwrap();
    let target = exe
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .unwrap();
    let swift = target.join("swift");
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
