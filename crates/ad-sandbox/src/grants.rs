//! The record of permission entries added to folders, so they can be removed.
//!
//! Entries stay after a command ends: adding or removing one rewrites the
//! permissions of the whole folder tree, which is too slow to do per command.

// Only the Windows sandbox changes folder permissions.
#![cfg_attr(not(windows), allow(dead_code))]

use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Grant {
    pub(crate) path: PathBuf,
    pub(crate) sid: String,
}

/// What [`crate::SandboxRunner::revoke_grants`] did.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RevokeReport {
    /// Folders whose sandbox entry was removed (or that no longer exist).
    pub removed: Vec<PathBuf>,
    /// Folders that could not be changed, with the reason. They stay recorded.
    pub failed: Vec<(PathBuf, String)>,
}

pub(crate) struct GrantStore {
    file: PathBuf,
    /// Also serializes permission changes: two concurrent read-modify-write
    /// updates of nested folders could lose one of the entries.
    lock: Mutex<()>,
}

impl GrantStore {
    pub(crate) fn new(file: PathBuf) -> Self {
        Self {
            file,
            lock: Mutex::new(()),
        }
    }

    fn load(&self) -> Result<Vec<Grant>> {
        let bytes = match std::fs::read(&self.file) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", self.file.display()));
            }
        };
        match serde_json::from_slice(&bytes) {
            Ok(grants) => Ok(grants),
            Err(_) => {
                // A crash can leave the file damaged. Keep it for inspection
                // instead of blocking every sandboxed command.
                let aside = self.file.with_extension("json.corrupt");
                std::fs::rename(&self.file, &aside)
                    .with_context(|| format!("set aside damaged {}", self.file.display()))?;
                Ok(Vec::new())
            }
        }
    }

    fn save(&self, grants: &[Grant]) -> Result<()> {
        if let Some(parent) = self.file.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        let temporary = self.file.with_extension("json.tmp");
        let json = serde_json::to_vec_pretty(grants)?;
        let write = || -> std::io::Result<()> {
            let mut file = std::fs::File::create(&temporary)?;
            std::io::Write::write_all(&mut file, &json)?;
            file.sync_all()?;
            std::fs::rename(&temporary, &self.file)
        };
        write().with_context(|| format!("write {}", self.file.display()))
    }

    /// Records `grant`, then runs `apply`. The record comes first so that an
    /// entry can never exist without being listed.
    pub(crate) fn grant(&self, grant: &Grant, apply: impl FnOnce() -> Result<bool>) -> Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut grants = self.load()?;
        let known = grants.contains(grant);
        if !known {
            grants.push(grant.clone());
            self.save(&grants)?;
        }
        match apply() {
            Ok(_) => Ok(()),
            Err(error) => {
                if !known {
                    grants.pop();
                    self.save(&grants)?;
                }
                Err(error)
            }
        }
    }

    pub(crate) fn revoke_all(&self, revoke: impl Fn(&Grant) -> Result<()>) -> Result<RevokeReport> {
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let grants = self.load()?;
        let mut report = RevokeReport::default();
        let mut kept = Vec::new();
        for grant in grants {
            let outcome = match grant.path.try_exists() {
                Ok(false) => Ok(()),
                _ => revoke(&grant),
            };
            match outcome {
                Ok(()) => report.removed.push(grant.path),
                Err(error) => {
                    report
                        .failed
                        .push((grant.path.clone(), format!("{error:#}")));
                    kept.push(grant);
                }
            }
        }
        if !report.removed.is_empty() {
            self.save(&kept)?;
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ad-sandbox-grants-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("grants.json")
    }

    #[test]
    fn failed_grants_are_not_recorded_and_failed_revokes_stay() {
        let file = temp_file("basic");
        let store = GrantStore::new(file.clone());
        let here = Grant {
            path: std::env::temp_dir(),
            sid: "S-1-5-21-1-2-3-4".into(),
        };
        let gone = Grant {
            path: file.with_file_name("no-such-folder"),
            sid: here.sid.clone(),
        };
        assert!(store.grant(&here, || anyhow::bail!("denied")).is_err());
        assert!(store.load().unwrap().is_empty());
        for grant in [&here, &gone, &here] {
            store.grant(grant, || Ok(true)).unwrap();
        }
        assert_eq!(store.load().unwrap().len(), 2);
        let report = store.revoke_all(|_| anyhow::bail!("locked")).unwrap();
        assert_eq!(report.removed, vec![gone.path.clone()]);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(store.load().unwrap(), vec![here]);
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_damaged_record_is_set_aside() {
        let file = temp_file("damaged");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, [0u8; 16]).unwrap();
        let store = GrantStore::new(file.clone());
        assert!(store.load().unwrap().is_empty());
        assert!(file.with_extension("json.corrupt").exists());
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }
}
