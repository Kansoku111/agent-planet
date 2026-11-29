//! The old app's data folder, only ever read: nothing in it is written, renamed, locked or
//! moved aside, even when it is damaged (docs/spec/data-formats.md 4.5).

use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::ImportError;

/// Written by this app only, so a folder holding it is not an old one.
const NEW_APP_LOCK: &str = "owner.lock";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OldAppState {
    Running,
    Stopped,
    /// This system gives no way to tell.
    Unknown,
}

/// A checked old data folder.
#[derive(Clone, Debug)]
pub struct OldHome {
    /// As chosen, made absolute.
    path: PathBuf,
    /// With links resolved (and without Windows' `\\?\` prefix).
    real: PathBuf,
}

impl OldHome {
    /// Checks that `text` names an old data folder apart from this app's `new_home`.
    pub fn open(text: &str, new_home: &Path) -> Result<Self, ImportError> {
        // A path copied from Explorer comes with quotes.
        let text = text.trim();
        let text = text
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(text)
            .trim();
        if text.is_empty() {
            return Err(ImportError::NotChosen);
        }
        let path: PathBuf = std::path::absolute(text)
            .map_err(|_| ImportError::NoFolder(PathBuf::from(text)))?
            .components()
            .collect();
        if !path.is_dir() {
            return Err(ImportError::NoFolder(path));
        }
        let real = real_path(&path);
        let new_real = real_path(new_home);
        // Reading one while writing the other: neither may contain the other.
        if crate::paths::contains(&real, &new_real) || crate::paths::contains(&new_real, &real) {
            return Err(ImportError::Overlap(path));
        }
        if path.join(NEW_APP_LOCK).exists() {
            return Err(ImportError::NewAppFolder(path));
        }
        if !looks_like_old_home(&path) {
            return Err(ImportError::NotOldData(path));
        }
        Ok(OldHome { path, real })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn real_path(&self) -> &Path {
        &self.real
    }

    pub fn join(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }

    /// Whether the old app is serving this folder now, by its own lock: a named pipe on
    /// Windows and an abstract socket on Linux, named after the folder's real path
    /// (the old server/data-lock.js). Only looked at, never taken.
    pub fn running(&self) -> OldAppState {
        lock_state(&self.real)
    }
}

/// The old app creates `dsh-home` before anything else it keeps; a copy holding only the
/// task list or the settings is accepted too.
pub fn looks_like_old_home(path: &Path) -> bool {
    path.join("dsh-home").is_dir()
        || path.join("threads.json").is_file()
        || path.join("settings.json").is_file()
}

/// Where the old app keeps its data unless told otherwise (the old server/paths.js). Only
/// offered to the user as a suggestion: nothing is imported without being asked for.
pub fn default_old_home(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |name: &str| env(name).filter(|value| !value.is_empty());
    if let Some(home) = set("AGENT_DESK_HOME") {
        return std::path::absolute(home).ok();
    }
    let user = || set(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    Some(if cfg!(windows) {
        set("APPDATA")
            .map(PathBuf::from)
            .or_else(|| Some(user()?.join("AppData").join("Roaming")))?
            .join("AgentDesk")
    } else if cfg!(target_os = "macos") {
        user()?
            .join("Library")
            .join("Application Support")
            .join("AgentDesk")
    } else {
        set("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(user()?.join(".config")))?
            .join("agent-desk")
    })
}

/// The path with links resolved, or as given when it cannot be resolved.
pub(crate) fn real_path(path: &Path) -> PathBuf {
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = real.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        real
    }
}

/// The name of the old app's lock of the folder with this real path.
pub(crate) fn lock_name(real: &Path) -> String {
    let text = real.to_string_lossy();
    let identity = if cfg!(windows) {
        text.to_lowercase()
    } else {
        text.into_owned()
    };
    let hash: String = Sha256::digest(identity.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("agent-desk-data-{hash}")
}

#[cfg(windows)]
fn lock_state(real: &Path) -> OldAppState {
    let wanted = lock_name(real);
    // Listing the pipes does not connect to any of them.
    let Ok(pipes) = std::fs::read_dir(r"\\.\pipe\") else {
        return OldAppState::Unknown;
    };
    for pipe in pipes.flatten() {
        if pipe.file_name().to_string_lossy() == wanted {
            return OldAppState::Running;
        }
    }
    OldAppState::Stopped
}

#[cfg(target_os = "linux")]
fn lock_state(real: &Path) -> OldAppState {
    let wanted = format!("@{}", lock_name(real));
    match std::fs::read_to_string("/proc/net/unix") {
        Ok(table) => {
            if table
                .lines()
                .any(|line| line.split_whitespace().last() == Some(wanted.as_str()))
            {
                OldAppState::Running
            } else {
                OldAppState::Stopped
            }
        }
        Err(_) => OldAppState::Unknown,
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn lock_state(real: &Path) -> OldAppState {
    // The socket file stays behind after a crash, so its presence alone says nothing.
    let socket = real.join(".agent-desk-owner.sock");
    if !socket.exists() {
        return OldAppState::Stopped;
    }
    match std::os::unix::net::UnixStream::connect(&socket) {
        Ok(_) => OldAppState::Running,
        Err(_) => OldAppState::Unknown,
    }
}

/// Reads an old JSON file; `None` when there is none. A damaged file is an error: it stays
/// as it is (the old app would move it aside, which would change the old data).
pub(crate) fn read_json(file: &Path) -> Result<Option<Value>, String> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("読めません（{}）", error.kind())),
    };
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    // The parse error is left out: it can quote the content.
    serde_json::from_slice(bytes)
        .map(Some)
        .map_err(|_| "JSON として読めません（壊れています）".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_folder_follows_the_old_apps_rules() {
        let env = |name: &str| match name {
            "APPDATA" => Some("C:\\Users\\u\\AppData\\Roaming".to_owned()),
            "HOME" => Some("/home/u".to_owned()),
            _ => None,
        };
        let found = default_old_home(&env).unwrap();
        let last = found.file_name().unwrap().to_string_lossy().into_owned();
        assert!(last == "AgentDesk" || last == "agent-desk", "{last}");
        let set = |name: &str| (name == "AGENT_DESK_HOME").then(|| "x/old".to_owned());
        assert!(default_old_home(&set).unwrap().ends_with("old"));
    }

    #[test]
    fn only_old_folders_apart_from_this_apps_are_accepted() {
        let root = tempfile::tempdir().unwrap();
        let new = root.path().join("new");
        let old = root.path().join("old");
        std::fs::create_dir_all(&new).unwrap();
        std::fs::create_dir_all(old.join("dsh-home")).unwrap();

        let opened = OldHome::open(&format!("\"{}\"", old.display()), &new).unwrap();
        assert!(opened.path().ends_with("old"));
        assert!(matches!(
            OldHome::open("  ", &new),
            Err(ImportError::NotChosen)
        ));
        assert!(matches!(
            OldHome::open(&root.path().join("gone").to_string_lossy(), &new),
            Err(ImportError::NoFolder(_))
        ));
        let empty = root.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(matches!(
            OldHome::open(&empty.to_string_lossy(), &new),
            Err(ImportError::NotOldData(_))
        ));
        // This app's folder, or one inside or around it, is refused.
        std::fs::write(new.join("settings.json"), "{}").unwrap();
        assert!(matches!(
            OldHome::open(&new.to_string_lossy(), &new),
            Err(ImportError::Overlap(_))
        ));
        assert!(matches!(
            OldHome::open(&root.path().to_string_lossy(), &new),
            Err(ImportError::Overlap(_))
        ));
        std::fs::create_dir_all(new.join("inner/dsh-home")).unwrap();
        assert!(matches!(
            OldHome::open(&new.join("inner").to_string_lossy(), &new),
            Err(ImportError::Overlap(_))
        ));
        let other = root.path().join("other-new");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("threads.json"), "{}").unwrap();
        std::fs::write(other.join("owner.lock"), "").unwrap();
        assert!(matches!(
            OldHome::open(&other.to_string_lossy(), &new),
            Err(ImportError::NewAppFolder(_))
        ));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_running_old_app_is_noticed_by_its_pipe() {
        use tokio::net::windows::named_pipe::ServerOptions;
        let root = tempfile::tempdir().unwrap();
        let new = root.path().join("new");
        let old = root.path().join("Old Data");
        std::fs::create_dir_all(&new).unwrap();
        std::fs::create_dir_all(old.join("dsh-home")).unwrap();
        let opened = OldHome::open(&old.to_string_lossy(), &new).unwrap();
        assert_eq!(opened.running(), OldAppState::Stopped);
        let name = format!(r"\\.\pipe\{}", lock_name(opened.real_path()));
        let pipe = ServerOptions::new().create(&name).unwrap();
        assert_eq!(opened.running(), OldAppState::Running);
        drop(pipe);
        assert_eq!(opened.running(), OldAppState::Stopped);
    }

    /// The old app computes the name from Node's realpath, lowercased on Windows.
    #[test]
    fn the_lock_name_ignores_case_on_windows() {
        let lower = lock_name(Path::new(r"c:\users\u\agentdesk"));
        let mixed = lock_name(Path::new(r"C:\Users\U\AgentDesk"));
        assert!(lower.starts_with("agent-desk-data-") && lower.len() == 16 + 64);
        assert_eq!(lower == mixed, cfg!(windows));
    }
}
