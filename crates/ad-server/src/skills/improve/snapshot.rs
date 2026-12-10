//! The state of a skill or an AGENTS.md before an improvement, so that the user can put it
//! back whole. Copies, not git: a skill can be a single file, AGENTS.md is one file of a
//! project whose own git must stay untouched, and both are small. Kept in the app's data
//! folder; one per target, replaced by the next improvement of it.
//!
//! What a skill folder installs for itself (`.venv`, `node_modules`) and files over
//! [`MAX_FILE`] are left as they are, in the copy and when putting it back; links inside
//! the folder are not followed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

const MAX_FILE: u64 = 5 * 1024 * 1024;
const MAX_TOTAL: u64 = 100 * 1024 * 1024;
const SKIPPED_FOLDERS: &[&str] = &[
    ".git",
    ".venv",
    "venv",
    "node_modules",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
];
const MANIFEST: &str = "manifest.json";
/// Beside the copy: what the last putting back overwrote or removed.
const REPLACED: &str = "replaced";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    /// What was copied: a folder, or a file (which may not have existed).
    target: PathBuf,
    folder: bool,
    /// Milliseconds since the epoch.
    at: i64,
    /// Relative paths with `/`; for a file, `""` when it existed.
    files: Vec<String>,
    /// Too large to copy: left alone when putting back.
    kept: Vec<String>,
    folders: Vec<String>,
}

pub struct Snapshots {
    root: PathBuf,
    /// [`MAX_TOTAL`]; smaller in tests, to see a copy fail part way.
    max_total: u64,
}

/// The files and folders below `folder`, without what is never copied.
struct Listing {
    files: Vec<(String, u64)>,
    folders: Vec<String>,
}

fn list(folder: &Path) -> anyhow::Result<Listing> {
    let mut listing = Listing {
        files: Vec::new(),
        folders: Vec::new(),
    };
    let mut pending = vec![(folder.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = pending.pop() {
        let entries =
            std::fs::read_dir(&dir).with_context(|| format!("{} を読めません", dir.display()))?;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = format!("{prefix}{name}");
            // A link or junction inside is not followed: what it points to is not the skill's.
            let kind = std::fs::symlink_metadata(entry.path())?;
            if kind.file_type().is_symlink() {
                continue;
            }
            if kind.is_dir() {
                if SKIPPED_FOLDERS.contains(&name.as_str()) {
                    continue;
                }
                listing.folders.push(relative.clone());
                pending.push((entry.path(), format!("{relative}/")));
            } else if kind.is_file() {
                listing.files.push((relative, kind.len()));
            }
        }
    }
    listing.files.sort();
    listing.folders.sort();
    Ok(listing)
}

fn same_bytes(a: &Path, b: &Path) -> bool {
    match (std::fs::read(a), std::fs::read(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

impl Snapshots {
    pub fn new(root: PathBuf) -> Self {
        Snapshots {
            root,
            max_total: MAX_TOTAL,
        }
    }

    /// One folder per key: `skill:<target>` or `agents:<workspace>`.
    fn dir(&self, key: &str) -> PathBuf {
        let key = if cfg!(windows) {
            key.to_lowercase()
        } else {
            key.to_string()
        };
        let hash = Sha256::digest(key.as_bytes());
        let id: String = hash.iter().take(8).map(|b| format!("{b:02x}")).collect();
        self.root.join(id)
    }

    fn manifest(&self, key: &str) -> Option<Manifest> {
        let bytes = std::fs::read(self.dir(key).join(MANIFEST)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// The place the copy under `key` was taken of.
    pub fn target(&self, key: &str) -> Option<PathBuf> {
        self.manifest(key).map(|manifest| manifest.target)
    }

    /// Copies `target` as it is now under `key`, replacing an earlier copy.
    ///
    /// The new copy is made beside the earlier one and only takes its place once whole: a
    /// copy that fails part way (too large, a file that cannot be read) must not cost the
    /// user the earlier one, which is still what putting back would use.
    pub fn take(&self, key: &str, target: &Path) -> anyhow::Result<()> {
        let dir = self.dir(key);
        let fresh = dir.with_extension("new");
        let old = dir.with_extension("old");
        // Left by a take or a swap cut short (the app closed in between).
        for leftover in [&fresh, &old] {
            if leftover.exists() {
                std::fs::remove_dir_all(leftover).context("前の保存の残りを消せません")?;
            }
        }
        if let Err(error) = self.copy(&fresh, target) {
            let _ = std::fs::remove_dir_all(&fresh);
            return Err(error);
        }
        if dir.exists()
            && let Err(error) = std::fs::rename(&dir, &old)
        {
            let _ = std::fs::remove_dir_all(&fresh);
            return Err(error).context("前の保存を置き換えられません");
        }
        if let Err(error) = std::fs::rename(&fresh, &dir) {
            let _ = std::fs::rename(&old, &dir);
            let _ = std::fs::remove_dir_all(&fresh);
            return Err(error).context("保存を置き換えられません");
        }
        let _ = std::fs::remove_dir_all(&old);
        Ok(())
    }

    /// Makes a copy of `target` in `dir`, which does not exist yet.
    fn copy(&self, dir: &Path, target: &Path) -> anyhow::Result<()> {
        let files = dir.join("files");
        std::fs::create_dir_all(&files)?;
        let folder = target.is_dir();
        let mut manifest = Manifest {
            target: target.to_path_buf(),
            folder,
            at: crate::tasks::model::now_ms() as i64,
            files: Vec::new(),
            kept: Vec::new(),
            folders: Vec::new(),
        };
        if folder {
            let listing = list(target)?;
            let mut total = 0;
            for (relative, len) in listing.files {
                if len > MAX_FILE {
                    manifest.kept.push(relative);
                    continue;
                }
                total += len;
                ensure!(
                    total <= self.max_total,
                    "{} が大きすぎるため、元に戻すための保存ができません",
                    target.display()
                );
                let copy = files.join(&relative);
                if let Some(parent) = copy.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(target.join(&relative), &copy)
                    .with_context(|| format!("{relative} を保存できません"))?;
                manifest.files.push(relative);
            }
            manifest.folders = listing.folders;
        } else if target.is_file() {
            std::fs::copy(target, files.join("file"))
                .with_context(|| format!("{} を保存できません", target.display()))?;
            manifest.files.push(String::new());
        }
        // Written last: a copy cut short has no manifest and is never put back.
        std::fs::write(dir.join(MANIFEST), serde_json::to_vec_pretty(&manifest)?)?;
        Ok(())
    }

    /// Whether `target` differs from its copy under `key`; false when there is none.
    pub fn changed(&self, key: &str, target: &Path) -> bool {
        let Some(manifest) = self.manifest(key) else {
            return false;
        };
        if manifest.target != target {
            return false;
        }
        let files = self.dir(key).join("files");
        if !manifest.folder {
            return match manifest.files.is_empty() {
                true => target.exists(),
                false => !same_bytes(&files.join("file"), target),
            };
        }
        let Ok(listing) = list(target) else {
            return true;
        };
        let now: BTreeSet<&str> = listing
            .files
            .iter()
            .map(|(name, _)| name.as_str())
            .filter(|name| !manifest.kept.iter().any(|kept| kept == name))
            .collect();
        let then: BTreeSet<&str> = manifest.files.iter().map(String::as_str).collect();
        now != then
            || manifest
                .files
                .iter()
                .any(|name| !same_bytes(&files.join(name), &target.join(name)))
    }

    /// Puts `target` back as its copy under `key` has it: changed and removed files are
    /// written again, files added since are removed.
    ///
    /// What it overwrites or removes is first kept in `replaced/` beside the copy, until the
    /// next putting back. The copy can be weeks old, and by then the folder may hold work
    /// that no improvement made (a skill's own data, the user's edits), which nothing else
    /// could bring back.
    pub fn restore(&self, key: &str, target: &Path) -> anyhow::Result<()> {
        let Some(manifest) = self.manifest(key) else {
            bail!("元に戻すための保存がありません");
        };
        ensure!(manifest.target == target, "保存した場所と違います");
        let dir = self.dir(key);
        let files = dir.join("files");
        let replaced = dir.join(REPLACED);
        // What the last putting back kept goes only when this one has something to keep: a
        // second putting back in a row (a double click, a stale button in another window)
        // finds the target already as the copy has it and must not lose the first one's.
        let cleared = std::cell::Cell::new(false);
        let keep = |name: &str, from: &Path| -> anyhow::Result<()> {
            if !cleared.replace(true) && replaced.exists() {
                std::fs::remove_dir_all(&replaced).context("前に退避したファイルを消せません")?;
            }
            let to = replaced.join(name);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(from, &to)
                .with_context(|| format!("{} を退避できません", from.display()))?;
            Ok(())
        };
        if !manifest.folder {
            let saved = files.join("file");
            if manifest.files.is_empty() {
                if target.exists() {
                    keep("file", target)?;
                    std::fs::remove_file(target)?;
                }
            } else if !same_bytes(&saved, target) {
                if target.is_file() {
                    keep("file", target)?;
                }
                std::fs::copy(saved, target)?;
            }
            return Ok(());
        }
        std::fs::create_dir_all(target)?;
        let listing = list(target)?;
        for (name, _) in &listing.files {
            let saved = manifest.files.contains(name) || manifest.kept.contains(name);
            if !saved {
                keep(name, &target.join(name))?;
                std::fs::remove_file(target.join(name))
                    .with_context(|| format!("{name} を削除できません"))?;
            }
        }
        for name in &manifest.files {
            let path = target.join(name);
            if same_bytes(&files.join(name), &path) {
                continue;
            }
            if path.is_file() {
                keep(name, &path)?;
            }
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(files.join(name), &path)
                .with_context(|| format!("{name} を戻せません"))?;
        }
        // Folders made since, deepest first, when nothing is left in them.
        for folder in listing.folders.iter().rev() {
            if !manifest.folders.contains(folder) {
                let _ = std::fs::remove_dir(target.join(folder));
            }
        }
        for folder in &manifest.folders {
            std::fs::create_dir_all(target.join(folder))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("ad-improve-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn a_skill_folder_goes_back_whole() {
        let base = folder("skill");
        let skill = base.join("skill");
        std::fs::create_dir_all(skill.join("references")).unwrap();
        std::fs::create_dir_all(skill.join(".venv")).unwrap();
        std::fs::write(skill.join("SKILL.md"), "one").unwrap();
        std::fs::write(skill.join("references/a.md"), "a").unwrap();
        std::fs::write(skill.join(".venv/lib.py"), "dep").unwrap();
        let snapshots = Snapshots::new(base.join("snapshots"));
        let key = format!("skill:{}", skill.display());
        assert!(!snapshots.changed(&key, &skill));

        snapshots.take(&key, &skill).unwrap();
        assert!(!snapshots.changed(&key, &skill));
        std::fs::write(skill.join("SKILL.md"), "two").unwrap();
        std::fs::remove_file(skill.join("references/a.md")).unwrap();
        std::fs::create_dir_all(skill.join("new/deep")).unwrap();
        std::fs::write(skill.join("new/deep/b.md"), "b").unwrap();
        std::fs::write(skill.join(".venv/lib.py"), "dep 2").unwrap();
        assert!(snapshots.changed(&key, &skill));

        snapshots.restore(&key, &skill).unwrap();
        assert_eq!(
            std::fs::read_to_string(skill.join("SKILL.md")).unwrap(),
            "one"
        );
        assert_eq!(
            std::fs::read_to_string(skill.join("references/a.md")).unwrap(),
            "a"
        );
        assert!(!skill.join("new").exists());
        // What the skill installed for itself is not the skill's text.
        assert_eq!(
            std::fs::read_to_string(skill.join(".venv/lib.py")).unwrap(),
            "dep 2"
        );
        assert!(!snapshots.changed(&key, &skill));
        // What putting back took away can still be found.
        let replaced = snapshots.dir(&key).join(REPLACED);
        assert_eq!(
            std::fs::read_to_string(replaced.join("SKILL.md")).unwrap(),
            "two"
        );
        assert_eq!(
            std::fs::read_to_string(replaced.join("new/deep/b.md")).unwrap(),
            "b"
        );
        assert!(!replaced.join("references").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_copy_that_fails_part_way_keeps_the_earlier_one() {
        let base = folder("failed-take");
        let skill = base.join("skill");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "one").unwrap();
        let mut snapshots = Snapshots::new(base.join("snapshots"));
        snapshots.max_total = 10;
        let key = "skill:x";
        snapshots.take(key, &skill).unwrap();

        std::fs::write(skill.join("SKILL.md"), "two").unwrap();
        std::fs::write(skill.join("big.md"), "more than ten bytes").unwrap();
        assert!(snapshots.take(key, &skill).is_err());
        assert!(snapshots.changed(key, &skill));
        assert!(!snapshots.dir(key).with_extension("new").exists());
        snapshots.restore(key, &skill).unwrap();
        assert_eq!(
            std::fs::read_to_string(skill.join("SKILL.md")).unwrap(),
            "one"
        );
        assert!(!skill.join("big.md").exists());

        // A later copy that succeeds replaces it.
        std::fs::write(skill.join("SKILL.md"), "three").unwrap();
        snapshots.take(key, &skill).unwrap();
        assert!(!snapshots.changed(key, &skill));
        assert!(!snapshots.dir(key).with_extension("old").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn putting_back_twice_keeps_what_the_first_took_away() {
        let base = folder("restore-twice");
        let file = base.join("AGENTS.md");
        std::fs::write(&file, "old").unwrap();
        let snapshots = Snapshots::new(base.join("snapshots"));
        snapshots.take("agents:x", &file).unwrap();
        std::fs::write(&file, "edited").unwrap();
        snapshots.restore("agents:x", &file).unwrap();
        snapshots.restore("agents:x", &file).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old");
        let replaced = snapshots.dir("agents:x").join(REPLACED).join("file");
        assert_eq!(std::fs::read_to_string(&replaced).unwrap(), "edited");

        // A putting back that keeps something new replaces what was kept before.
        std::fs::write(&file, "edited again").unwrap();
        snapshots.restore("agents:x", &file).unwrap();
        assert_eq!(std::fs::read_to_string(&replaced).unwrap(), "edited again");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_file_that_did_not_exist_is_removed_again() {
        let base = folder("agents");
        let file = base.join("AGENTS.md");
        let snapshots = Snapshots::new(base.join("snapshots"));
        snapshots.take("agents:x", &file).unwrap();
        std::fs::write(&file, "new").unwrap();
        assert!(snapshots.changed("agents:x", &file));
        snapshots.restore("agents:x", &file).unwrap();
        assert!(!file.exists());
        let replaced = snapshots.dir("agents:x").join(REPLACED).join("file");
        assert_eq!(std::fs::read_to_string(replaced).unwrap(), "new");

        std::fs::write(&file, "old").unwrap();
        snapshots.take("agents:x", &file).unwrap();
        std::fs::write(&file, "edited").unwrap();
        snapshots.restore("agents:x", &file).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old");
        assert!(
            snapshots
                .restore("agents:y", &file)
                .unwrap_err()
                .to_string()
                .contains("保存がありません")
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
