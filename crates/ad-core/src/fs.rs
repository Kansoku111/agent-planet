//! Replacing whole files, for every crate that keeps state on disk.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Waits before trying a rename again: Windows refuses to replace a file that an
/// antivirus or indexer has open for a moment (the old app's json-file.js).
const RENAME_RETRY_MS: [u64; 8] = [20, 40, 80, 160, 200, 200, 200, 200];

/// Who may read a file [`write_atomic`] writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FileAccess {
    /// Whatever the folder gives new files.
    #[default]
    Inherited,
    /// Mode 0600 where the system has file modes. Windows has none; a crate that needs a
    /// protected access list there sets it with [`write_atomic_with`].
    OwnerOnly,
}

/// Replaces `path` with `bytes`, so that a reader sees the old file or the new one and
/// never half of it. The data reaches the disk before the rename: the old app once got a
/// zero-filled settings file out of an OS crash. Missing folders are created.
pub fn write_atomic(path: &Path, bytes: &[u8], access: FileAccess) -> io::Result<()> {
    write_atomic_with(path, bytes, access, |_| Ok(()))
}

/// [`write_atomic`], running `secure` on the new file before any content goes in, so that
/// a secret is never readable by anyone else. Its failure fails the write: a secret is not
/// written unprotected.
pub fn write_atomic_with(
    path: &Path,
    bytes: &[u8],
    access: FileAccess,
    secure: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    // Unique per write: two writers of one file at once must not share a temporary, or one
    // renames the other's half-written file.
    let temporary = sibling(path, &format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = write_new(&temporary, bytes, access, secure)
        .and_then(|()| rename_with_retry(&temporary, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    } else {
        sync_folder(path);
    }
    result
}

fn write_new(
    path: &Path,
    bytes: &[u8],
    access: FileAccess,
    secure: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if access == FileAccess::OwnerOnly {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = access;
    let mut file = options.open(path)?;
    secure(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Makes the rename itself survive a power loss. Windows has no such call.
fn sync_folder(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(folder) = std::fs::File::open(parent)
    {
        let _ = folder.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// `std::fs::rename`, tried again while another program holds the target for a moment.
pub fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    let mut waits = RENAME_RETRY_MS.iter();
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let held = matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::ResourceBusy
                ) || is_sharing_violation(&error);
                match waits.next() {
                    Some(&wait) if held => std::thread::sleep(Duration::from_millis(wait)),
                    _ => return Err(error),
                }
            }
        }
    }
}

fn is_sharing_violation(error: &io::Error) -> bool {
    // ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION.
    cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33))
}

/// `settings.json` → `settings.json.<suffix>`.
pub fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("ad-core-fs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        folder
    }

    #[test]
    fn a_file_is_replaced_in_a_folder_made_for_it() {
        let home = folder("replace");
        let file = home.join("deep").join("a.json");
        write_atomic(&file, b"one", FileAccess::Inherited).unwrap();
        write_atomic(&file, b"two", FileAccess::OwnerOnly).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"two");
        let left = std::fs::read_dir(file.parent().unwrap()).unwrap().count();
        assert_eq!(left, 1, "no temporary file is left");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn writes_of_one_file_at_once_all_land_whole() {
        let home = folder("together");
        let file = home.join("child.md");
        let writers: Vec<_> = (0..8)
            .map(|writer| {
                let file = file.clone();
                std::thread::spawn(move || {
                    let text = format!("writer {writer} ").repeat(2000);
                    for _ in 0..20 {
                        write_atomic(&file, text.as_bytes(), FileAccess::OwnerOnly).unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let text = std::fs::read_to_string(&file).unwrap();
        let first = text.split(' ').take(2).collect::<Vec<_>>().join(" ");
        assert_eq!(text, format!("{first} ").repeat(2000));
        let left = std::fs::read_dir(&home).unwrap().count();
        assert_eq!(left, 1, "no temporary file is left");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_failed_secure_step_writes_nothing() {
        let home = folder("secure");
        let file = home.join("secret.json");
        let refused = write_atomic_with(&file, b"key", FileAccess::OwnerOnly, |_| {
            Err(io::Error::other("no access list"))
        });
        assert!(refused.is_err());
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn owner_only_files_are_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = folder("mode");
        let file = home.join("secret.json");
        write_atomic(&file, b"key", FileAccess::OwnerOnly).unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_dir_all(home).unwrap();
    }
}
