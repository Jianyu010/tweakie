//! Links the SQLite that the platform already ships.
//!
//! `rusqlite` is built without its vendored C amalgamation: the CI runner cross-compiles the
//! Windows and macOS targets from Linux and has no C toolchain for either. Windows provides
//! `winsqlite3.dll` (Windows 10 2004+), and macOS/Linux provide `libsqlite3`; both include FTS5
//! on the versions Tweakie supports, which `database` verifies at open time.
//!
//! `rusqlite`'s linked build asks the linker for `sqlite3`. On Windows the platform library is
//! `winsqlite3`, so this script synthesizes a `sqlite3.lib` import library in `OUT_DIR` from
//! `sqlite3.def`; the import library still names `winsqlite3.dll` at load time. If `rust-lld`
//! cannot make it, the MSVC SDK's own `winsqlite3.lib` is copied instead.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=sqlite3.def");
    match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("windows") => windows_import_library(),
        Ok("linux") => linux_redirect(),
        _ => {}
    }
}

fn windows_import_library() {
    let out = out_dir();
    if windows_import_library_with_lld(&out) || copy_sdk_winsqlite3(&out) {
        println!("cargo:rustc-link-search=native={}", out.display());
    } else {
        println!(
            "cargo:warning=no rust-lld or winsqlite3.lib on this host; linking sqlite3 will fail"
        );
    }
}

fn windows_import_library_with_lld(out: &Path) -> bool {
    let Some(lld) = rust_lld() else {
        return false;
    };
    let Some(machine) = machine() else {
        return false;
    };
    let def = Path::new(env!("CARGO_MANIFEST_DIR")).join("sqlite3.def");
    let target = out.join("sqlite3.lib");
    Command::new(lld)
        .args(["-flavor", "link", "/lib"])
        .arg(format!("/def:{}", def.display()))
        .arg(format!("/out:{}", target.display()))
        .arg(format!("/machine:{machine}"))
        .status()
        .is_ok_and(|status| status.success())
        && target.is_file()
}

/// The import library names `winsqlite3.dll`; copying the SDK's own file gets the same result
/// without running a linker.
fn copy_sdk_winsqlite3(out: &Path) -> bool {
    for directory in windows_library_directories() {
        let source = directory.join("winsqlite3.lib");
        if source.is_file() && fs::copy(&source, out.join("sqlite3.lib")).is_ok() {
            return true;
        }
    }
    false
}

fn windows_library_directories() -> Vec<PathBuf> {
    let mut directories: Vec<PathBuf> = env::var("LIB")
        .unwrap_or_default()
        .split(';')
        .filter(|part| !part.trim().is_empty())
        .map(PathBuf::from)
        .collect();
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") => "x64",
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => return directories,
    };
    for root in ["ProgramFiles(x86)", "ProgramFiles"] {
        let Ok(root) = env::var(root) else {
            continue;
        };
        let kits = Path::new(&root).join("Windows Kits").join("10").join("Lib");
        let Ok(entries) = fs::read_dir(&kits) else {
            continue;
        };
        let mut versions: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .map(|e| e.path())
            .collect();
        versions.sort();
        for version in versions.into_iter().rev() {
            directories.push(version.join("um").join(arch));
        }
    }
    directories
}

fn rust_lld() -> Option<PathBuf> {
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let sysroot = Command::new(&rustc)
        .args(["--print", "sysroot"])
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let sysroot = PathBuf::from(String::from_utf8(sysroot.stdout).ok()?.trim());
    let version = Command::new(&rustc).arg("-vV").output().ok()?;
    let version = String::from_utf8(version.stdout).ok()?;
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))?
        .trim();
    let name = if cfg!(windows) {
        "rust-lld.exe"
    } else {
        "rust-lld"
    };
    let candidate = sysroot
        .join("lib")
        .join("rustlib")
        .join(host)
        .join("bin")
        .join(name);
    candidate.is_file().then_some(candidate)
}

fn machine() -> Option<&'static str> {
    match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") => Some("x64"),
        Ok("aarch64") => Some("arm64"),
        Ok("x86") => Some("x86"),
        _ => None,
    }
}

/// A Linux host may have `libsqlite3.so.0` without the `-dev` package's unversioned symlink.
/// Point the linker at the runtime library instead of requiring root to install the package.
#[cfg(unix)]
fn linux_redirect() {
    let out = out_dir();
    if let Some(library) = linux_shared_library() {
        let link = out.join("libsqlite3.so");
        // A cached OUT_DIR may already hold the link; replace it instead of silently failing
        // and skipping the search path on an incremental build.
        let _ = std::fs::remove_file(&link);
        if std::os::unix::fs::symlink(&library, &link).is_ok() || link.exists() {
            println!("cargo:rustc-link-search=native={}", out.display());
        }
    }
}

#[cfg(not(unix))]
fn linux_redirect() {}

#[cfg(unix)]
fn linux_shared_library() -> Option<PathBuf> {
    if let Ok(output) = Command::new("ldconfig").arg("-p").output()
        && output.status.success()
    {
        let listing = String::from_utf8_lossy(&output.stdout);
        if let Some(path) = listing.lines().find_map(|line| {
            line.split_whitespace()
                .find(|part| part.starts_with("libsqlite3.so.0"))
                .and_then(|_| line.split("=> ").nth(1))
                .map(PathBuf::from)
        }) {
            return Some(path);
        }
    }
    [
        "/lib/x86_64-linux-gnu/libsqlite3.so.0",
        "/usr/lib/x86_64-linux-gnu/libsqlite3.so.0",
        "/lib/aarch64-linux-gnu/libsqlite3.so.0",
        "/usr/lib/aarch64-linux-gnu/libsqlite3.so.0",
        "/lib64/libsqlite3.so.0",
        "/usr/lib64/libsqlite3.so.0",
        "/usr/lib/libsqlite3.so.0",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|path| path.is_file())
}

fn out_dir() -> PathBuf {
    PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set for build scripts"))
}
