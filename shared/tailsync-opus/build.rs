use std::{env, path::PathBuf};

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let opus_dir = manifest_dir.join("vendor/opus-1.6.1");

    for relative in [
        "build.rs",
        "vendor/opus-1.6.1/CMakeLists.txt",
        "vendor/opus-1.6.1/package_version",
        "vendor/opus-1.6.1/cmake",
        "vendor/opus-1.6.1/include",
        "vendor/opus-1.6.1/src",
        "vendor/opus-1.6.1/celt",
        "vendor/opus-1.6.1/silk",
        "vendor/opus-1.6.1/dnn",
    ] {
        println!(
            "cargo:rerun-if-changed={}",
            manifest_dir.join(relative).display()
        );
    }

    let mut cfg = cmake::Config::new(&opus_dir);
    // Match TS3-mobile's hardened static libopus 1.6.1 build configuration.
    cfg.define("BUILD_SHARED_LIBS", "OFF")
        .define("BUILD_TESTING", "OFF")
        .define("OPUS_BUILD_SHARED_LIBRARY", "OFF")
        .define("OPUS_BUILD_TESTING", "OFF")
        .define("OPUS_BUILD_PROGRAMS", "OFF")
        .define("OPUS_CUSTOM_MODES", "OFF")
        .define("OPUS_FIXED_POINT", "OFF")
        .define("OPUS_ENABLE_FLOAT_API", "ON")
        .define("OPUS_FLOAT_APPROX", "OFF")
        .define("OPUS_FAST_MATH", "OFF")
        .define("OPUS_DEEP_PLC", "OFF")
        .define("OPUS_DRED", "OFF")
        .define("OPUS_OSCE", "OFF")
        .define("OPUS_HARDENING", "ON")
        .define("OPUS_INSTALL_PKG_CONFIG_MODULE", "OFF")
        .define("OPUS_INSTALL_CMAKE_CONFIG_MODULE", "OFF");

    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        cfg.define("OPUS_STATIC_RUNTIME", "OFF");
        // Rust on Windows MSVC always links the release CRT (msvcrt), even in
        // debug/test builds; forcing CMake Release avoids /MDd Debug CRT
        // references (__imp__CrtDbgReportW) breaking `cargo test`.
        cfg.profile("Release");
    }

    let dst = cfg.build();
    for subdir in ["lib", "lib64"] {
        let candidate = dst.join(subdir);
        if candidate.is_dir() {
            println!("cargo:rustc-link-search=native={}", candidate.display());
        }
    }
    println!("cargo:rustc-link-lib=static=opus");
}
