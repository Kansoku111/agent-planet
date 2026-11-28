//! A fingerprint of the code a server process runs: this executable and the built UI. A launch
//! compares it with the running instance and replaces an instance that predates an update.
//!
//! Like the old app's, it is made from sizes and modification times, not contents, so it says
//! nothing about sources that were not built.

use std::path::Path;
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};

/// Modification time in milliseconds and size; zeros for a missing file.
fn stat(file: &Path) -> (u128, u64) {
    std::fs::metadata(file)
        .ok()
        .map(|meta| {
            let modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
            (modified.map_or(0, |time| time.as_millis()), meta.len())
        })
        .unwrap_or_default()
}

pub fn code_stamp(exe: &Path, web_dist: &Path) -> String {
    let mut hash = Sha256::new();
    for (label, file) in [
        ("server", exe.to_path_buf()),
        ("ui", web_dist.join("index.html")),
    ] {
        let (modified, size) = stat(&file);
        hash.update(format!("{label}:{modified}:{size}\n"));
    }
    hash.finalize()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// When the UI bundle was built; the page reloads itself when this changes.
pub fn ui_build(web_dist: &Path) -> String {
    stat(&web_dist.join("index.html")).0.to_string()
}
