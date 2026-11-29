//! What earlier imports brought, in `import-state.json` (settings and tasks) and
//! `import-files.json` (copied files) of this app's data folder. They keep running the
//! import again from making copies, from bringing back what the user deleted since, and
//! from taking the leftovers of an interrupted import for the user's own files.
//!
//! The copied files are apart: there can be many, and the other file is saved after every task.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::ImportError;

const FILE: &str = "import-state.json";
const FILES_FILE: &str = "import-files.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TaskState {
    /// Its files are being written; they are the import's own until it is in the list.
    Writing,
    Done,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Ledger {
    version: u32,
    /// The settings are merged only once: merging again would undo what the user changed.
    #[serde(default)]
    pub settings: bool,
    #[serde(default)]
    pub tasks: BTreeMap<String, TaskState>,
    /// Copied files, e.g. `my-pc/notes.txt` or `skills/review`.
    #[serde(skip)]
    pub files: BTreeSet<String>,
    #[serde(skip)]
    home: PathBuf,
}

#[derive(Default, Serialize, Deserialize)]
struct CopiedFiles {
    version: u32,
    #[serde(default)]
    files: BTreeSet<String>,
}

/// `None` when there is no such record yet. One that cannot be read stops the import:
/// guessing could duplicate or bring back what the user deleted. It is left as it is.
fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, ImportError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(ImportError::Record(path.to_path_buf())),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| ImportError::Record(path.to_path_buf()))
}

impl Ledger {
    pub fn load(home: &Path) -> Result<Self, ImportError> {
        let path = home.join(FILE);
        let mut ledger = match read::<Ledger>(&path)? {
            Some(ledger) if ledger.version == 1 => ledger,
            Some(_) => return Err(ImportError::Record(path)),
            None => Ledger {
                version: 1,
                settings: false,
                tasks: BTreeMap::new(),
                files: BTreeSet::new(),
                home: PathBuf::new(),
            },
        };
        let path = home.join(FILES_FILE);
        match read::<CopiedFiles>(&path)? {
            Some(copied) if copied.version == 1 => ledger.files = copied.files,
            Some(_) => return Err(ImportError::Record(path)),
            None => {}
        }
        ledger.home = home.to_path_buf();
        Ok(ledger)
    }

    /// Saves the settings and tasks.
    pub fn save(&self) -> Result<(), ImportError> {
        write(&self.home.join(FILE), self)
    }

    /// Saves the copied files.
    pub fn save_files(&self) -> Result<(), ImportError> {
        let copied = CopiedFiles {
            version: 1,
            files: self.files.clone(),
        };
        write(&self.home.join(FILES_FILE), &copied)
    }
}

fn write<T: Serialize>(path: &Path, value: &T) -> Result<(), ImportError> {
    serde_json::to_vec(value)
        .map_err(io::Error::other)
        .and_then(|bytes| write_atomic(path, &bytes))
        .map_err(|source| ImportError::RecordWrite {
            path: path.to_path_buf(),
            source,
        })
}

/// Replaces `path` so that a crash leaves the old or the new content.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        // Windows refuses to replace a file a virus scanner holds open for a moment.
        let mut wait = Duration::from_millis(10);
        for _ in 0..6 {
            match std::fs::rename(&temporary, path) {
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    std::thread::sleep(wait);
                    wait *= 2;
                }
                other => return other,
            }
        }
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_damaged_record_stops_the_import_and_stays() {
        let home = tempfile::tempdir().unwrap();
        let mut ledger = Ledger::load(home.path()).unwrap();
        ledger.tasks.insert("a".into(), TaskState::Writing);
        ledger.settings = true;
        ledger.files.insert("skills/x".into());
        ledger.save().unwrap();
        ledger.save_files().unwrap();
        let again = Ledger::load(home.path()).unwrap();
        assert!(again.settings);
        assert!(again.files.contains("skills/x"));
        assert_eq!(again.tasks["a"], TaskState::Writing);
        std::fs::write(home.path().join(FILE), "{oops").unwrap();
        assert!(matches!(
            Ledger::load(home.path()),
            Err(ImportError::Record(_))
        ));
        assert_eq!(std::fs::read(home.path().join(FILE)).unwrap(), b"{oops");
    }
}
