//! Test helpers: unique temporary directories, cleaned up by the caller.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A fresh empty directory under the system temp dir, unique per call within the process.
pub fn unique_temp_dir(tag: &str) -> PathBuf {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("tweakie-{tag}-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a fresh temp dir");
    dir
}
