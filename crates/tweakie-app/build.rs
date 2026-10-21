fn main() {
    let host = std::env::var("HOST").unwrap_or_default();
    let target = std::env::var("TARGET").unwrap_or_default();
    let cross_windows = target.contains("windows") && !host.contains("windows");
    if cross_windows {
        // A Windows target from a macOS/Linux host is only ever a type-check here (CI's
        // `clippy --target x86_64-pc-windows-msvc`; msvc cannot link off Windows). tauri-build
        // would compile the Windows resource file (icon, version info) with llvm-rc, which those
        // hosts lack, so let it treat the build as host-native. Real Windows builds are unaffected.
        // SAFETY: build scripts are single-threaded.
        unsafe { std::env::set_var("TARGET", &host) };
    }
    tauri_build::build();
    if cross_windows {
        // `generate_context!` picks platform code from this; give it the real target back.
        println!("cargo:rustc-env=TAURI_ENV_TARGET_TRIPLE={target}");
    }
}
