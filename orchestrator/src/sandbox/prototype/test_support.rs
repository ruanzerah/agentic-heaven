//! Shared helpers for sandbox prototype tests.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Creates a unique directory under the process temporary directory.
pub(super) fn temp_dir(label: &str) -> PathBuf {
    let unique = format!(
        "ah-sandbox-{label}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            + u128::from(COUNTER.fetch_add(1, Ordering::Relaxed))
    );
    let path = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&path).expect("create test directory");
    path
}
