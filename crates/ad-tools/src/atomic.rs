//! Atomic file replacement and per-file serialization for `write` and `edit`.
//!
//! The new content goes to a temporary file next to the target and then takes
//! the target's name, so a crash never leaves half a file. Replacing the name
//! (not rewriting the content in place) also means a hard link inside the
//! workspace to a file outside it cannot be used to change that file.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use tokio::sync::OwnedMutexGuard;

type Locks = Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>;

static LOCKS: LazyLock<Locks> = LazyLock::new(Locks::default);

/// Holds off other `write`/`edit` calls on the same file, from any agent in
/// this process, so that no edit is based on content another one is replacing.
pub(crate) async fn lock(target: &Path) -> OwnedMutexGuard<()> {
    // Windows file names ignore case; two spellings of a new file must share a lock.
    let key = if cfg!(windows) {
        PathBuf::from(target.to_string_lossy().to_lowercase())
    } else {
        target.to_path_buf()
    };
    let mutex = {
        let mut locks = LOCKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks.retain(|_, entry| entry.strong_count() > 0);
        match locks.get(&key).and_then(Weak::upgrade) {
            Some(mutex) => mutex,
            None => {
                let mutex = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(key, Arc::downgrade(&mutex));
                mutex
            }
        }
    };
    mutex.lock_owned().await
}

fn create_temp(directory: &Path, name: &str) -> io::Result<(File, PathBuf)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut last = None;
    for _ in 0..8 {
        let unique = format!(
            ".{name}.{}.{}.{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.subsec_nanos()),
        );
        let path = directory.join(unique);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("could not create a temporary file")))
}

/// Writes `content` to `target`, creating missing folders. `existing` is the
/// target's metadata when it is being replaced. `before_commit` runs after the
/// content is on disk and right before it takes the target's name.
pub(crate) fn write(
    target: &Path,
    content: &[u8],
    existing: Option<&fs::Metadata>,
    before_commit: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let describe = |error: io::Error| {
        if error.kind() == io::ErrorKind::PermissionDenied {
            "permission denied".to_string()
        } else {
            error.to_string()
        }
    };
    let directory = target.parent().ok_or("the path has no parent directory")?;
    fs::create_dir_all(directory).map_err(describe)?;
    // The temporary name stays short even when the target's name is at the limit.
    let stem: String = target
        .file_name()
        .map(|name| name.to_string_lossy().chars().take(40).collect())
        .unwrap_or_default();
    let (mut file, temp) = create_temp(directory, &stem).map_err(describe)?;
    let result = (|| {
        // Replacing a read-only file would silently drop the user's protection.
        if existing.is_some_and(|info| info.permissions().readonly()) {
            return Err("permission denied: the file is read-only".to_string());
        }
        // Before the content goes in: a private file must never be readable
        // through its temporary copy.
        #[cfg(unix)]
        if let Some(info) = existing {
            file.set_permissions(info.permissions()).map_err(describe)?;
        }
        file.write_all(content).map_err(describe)?;
        file.sync_all().map_err(describe)?;
        drop(file);
        before_commit()?;
        publish(&temp, target, existing.is_some()).map_err(describe)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(not(windows))]
fn publish(temp: &Path, target: &Path, _replacing: bool) -> io::Result<()> {
    fs::rename(temp, target)
}

#[cfg(windows)]
fn publish(temp: &Path, target: &Path, replacing: bool) -> io::Result<()> {
    // Virus scanners and indexers hold new files open for a moment.
    const ATTEMPTS: u32 = 6;
    let mut attempt = 1;
    loop {
        let result = if replacing {
            replace_file(target, temp)
        } else {
            fs::rename(temp, target)
        };
        match result {
            // The target vanished while the content was being staged.
            Err(error) if replacing && error.kind() == io::ErrorKind::NotFound && temp.exists() => {
                return fs::rename(temp, target);
            }
            // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_UNABLE_TO_REMOVE_REPLACED
            Err(error)
                if attempt < ATTEMPTS && matches!(error.raw_os_error(), Some(5 | 32 | 1175)) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(u64::from(attempt) * 20));
                attempt += 1;
            }
            other => return other,
        }
    }
}

/// `ReplaceFileW` gives the new content the old file's ACL, attributes and
/// alternate streams; a plain rename would leave only what the folder grants.
#[cfg(windows)]
fn replace_file(replaced: &Path, replacement: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<u16>>()
    };
    let replaced = wide(replaced);
    let replacement = wide(replacement);
    // SAFETY: both pointers are NUL-terminated and outlive the call; the
    // remaining arguments are documented as optional and passed as null.
    let ok = unsafe {
        ReplaceFileW(
            replaced.as_ptr(),
            replacement.as_ptr(),
            std::ptr::null(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
