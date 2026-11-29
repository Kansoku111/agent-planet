//! Copying from the old data folder into this app's without ever replacing a file: one that
//! is already there with other content stays, and the user is told. A copy appears under its
//! name only when complete.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use serde::Serialize;

/// Names listed per outcome; the counts say how many there were.
const LISTED: usize = 50;
const SYSTEM_SKILLS: &str = ".system";

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Names {
    pub count: usize,
    /// The first of them.
    pub names: Vec<String>,
}

impl Names {
    pub(crate) fn push(&mut self, name: impl Into<String>) {
        self.count += 1;
        if self.names.len() < LISTED {
            self.names.push(name.into());
        }
    }
}

/// What copying one part of the old data did.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyReport {
    pub label: String,
    pub copied: usize,
    /// Already there with the same content.
    pub same: usize,
    /// Copied by an earlier import and deleted since: not brought back.
    pub not_restored: usize,
    /// Different content under the same name: this app's is kept.
    pub conflicts: Names,
    pub skipped: Names,
    pub failed: Names,
}

impl CopyReport {
    pub(crate) fn new(label: &str) -> Self {
        CopyReport {
            label: label.to_owned(),
            ..CopyReport::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.copied + self.same + self.not_restored == 0
            && self.conflicts.count + self.skipped.count + self.failed.count == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Copied {
    New,
    Same,
    /// Something else is under that name; it is left alone.
    Conflict,
}

fn same_content(a: &Path, b: &Path) -> io::Result<bool> {
    if std::fs::metadata(a)?.len() != std::fs::metadata(b)?.len() {
        return Ok(false);
    }
    let (mut a, mut b) = (File::open(a)?, File::open(b)?);
    let (mut left, mut right) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
    loop {
        let read = a.read(&mut left)?;
        if read == 0 {
            return Ok(b.read(&mut right)? == 0);
        }
        if b.read_exact(&mut right[..read]).is_err() || left[..read] != right[..read] {
            return Ok(false);
        }
    }
}

fn compare(source: &Path, target: &Path) -> io::Result<Copied> {
    let meta = std::fs::symlink_metadata(target)?;
    Ok(if meta.is_file() && same_content(source, target)? {
        Copied::Same
    } else {
        Copied::Conflict
    })
}

/// Copies the file `source` to `target` unless something is there.
pub(crate) fn copy_new(source: &Path, target: &Path) -> io::Result<Copied> {
    if std::fs::symlink_metadata(target).is_ok() {
        return compare(source, target);
    }
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::other("no parent folder"))?;
    std::fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".import-{}.tmp", uuid::Uuid::new_v4().simple()));
    let copied = (|| {
        std::fs::copy(source, &temporary)?;
        // A hard link never replaces; some drives cannot make one, and a read-only copy
        // could not be unlinked again.
        let read_only = std::fs::metadata(&temporary)?.permissions().readonly();
        if !read_only {
            match std::fs::hard_link(&temporary, target) {
                Ok(()) => return Ok(Copied::New),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    return compare(source, target);
                }
                Err(_) => {}
            }
        }
        if std::fs::symlink_metadata(target).is_ok() {
            return compare(source, target);
        }
        std::fs::rename(&temporary, target)?;
        Ok(Copied::New)
    })();
    if std::fs::symlink_metadata(&temporary).is_ok() {
        let _ = std::fs::remove_file(&temporary);
    }
    copied
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryKind {
    File,
    Folder,
    /// A link or a junction: following it could copy anything on the disk, or loop.
    Link,
    Other,
}

pub(crate) struct Walked {
    /// Relative to the walked folder, with `/`.
    pub relative: String,
    pub path: PathBuf,
    pub kind: EntryKind,
}

/// Everything under `root`, folders before their content, never following links. A folder
/// that cannot be read is reported in `unreadable`.
pub(crate) fn walk(root: &Path, unreadable: &mut Vec<String>) -> Vec<Walked> {
    let mut found = Vec::new();
    let mut folders = vec![(root.to_path_buf(), String::new())];
    while let Some((folder, prefix)) = folders.pop() {
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound || !prefix.is_empty() {
                    let name = prefix.trim_end_matches('/');
                    unreadable.push(format!("{name}（{}）", error.kind()));
                }
                continue;
            }
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let relative = format!("{prefix}{}", entry.file_name().to_string_lossy());
            let kind = match entry.file_type() {
                Ok(kind) if kind.is_symlink() => EntryKind::Link,
                Ok(kind) if kind.is_dir() => EntryKind::Folder,
                Ok(kind) if kind.is_file() => EntryKind::File,
                _ => EntryKind::Other,
            };
            if kind == EntryKind::Folder {
                folders.push((entry.path(), format!("{relative}/")));
            }
            found.push(Walked {
                relative,
                path: entry.path(),
                kind,
            });
        }
    }
    found
}

/// The files and bytes a copy of `root` would read.
pub(crate) fn measure(root: &Path) -> (usize, u64) {
    let mut unreadable = Vec::new();
    walk(root, &mut unreadable)
        .iter()
        .filter(|entry| entry.kind == EntryKind::File)
        .fold((0, 0), |(files, bytes), entry| {
            let size = std::fs::metadata(&entry.path).map_or(0, |meta| meta.len());
            (files + 1, bytes + size)
        })
}

/// Copies the folder `source` into `target` file by file. `done` holds what earlier imports
/// brought (as `<key>/<relative path>`), so that nothing deleted since comes back.
pub(crate) fn copy_folder(
    source: &Path,
    target: &Path,
    key: &str,
    done: &mut BTreeSet<String>,
    report: &mut CopyReport,
    cancelled: &dyn Fn() -> bool,
) {
    let mut unreadable = Vec::new();
    let entries = walk(source, &mut unreadable);
    for name in unreadable {
        report.failed.push(name);
    }
    for entry in entries {
        if cancelled() {
            return;
        }
        let to = target.join(&entry.relative);
        let name = format!("{key}/{}", entry.relative);
        let folder = entry.kind == EntryKind::Folder;
        let record = if folder { format!("{name}/") } else { name };
        if done.contains(&record) && std::fs::symlink_metadata(&to).is_err() {
            if !folder {
                report.not_restored += 1;
            }
            continue;
        }
        match entry.kind {
            EntryKind::Link => report
                .skipped
                .push(format!("{}（リンクはコピーしません）", entry.relative)),
            EntryKind::Other => report
                .skipped
                .push(format!("{}（ファイルではありません）", entry.relative)),
            EntryKind::Folder => match std::fs::create_dir_all(&to) {
                Ok(()) => {
                    done.insert(record);
                }
                Err(error) => report
                    .failed
                    .push(format!("{}（{}）", entry.relative, error.kind())),
            },
            EntryKind::File => match copy_new(&entry.path, &to) {
                Ok(Copied::Conflict) => report.conflicts.push(entry.relative),
                Ok(copied) => {
                    if copied == Copied::New {
                        report.copied += 1;
                    } else {
                        report.same += 1;
                    }
                    done.insert(record);
                }
                Err(error) => report
                    .failed
                    .push(format!("{}（{}）", entry.relative, error.kind())),
            },
        }
    }
}

/// Whether two skills (folders or single files) hold the same files.
fn same_tree(a: &Path, b: &Path) -> bool {
    let (Ok(left), Ok(right)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    if left.is_file() || right.is_file() {
        return left.is_file() && right.is_file() && same_content(a, b).unwrap_or(false);
    }
    let list = |root: &Path| {
        let mut unreadable = Vec::new();
        let mut entries: Vec<_> = walk(root, &mut unreadable)
            .into_iter()
            .filter(|entry| entry.kind == EntryKind::File)
            .map(|entry| (entry.relative, entry.path))
            .collect();
        entries.sort();
        entries
    };
    let (left, right) = (list(a), list(b));
    left.len() == right.len()
        && left
            .iter()
            .zip(&right)
            .all(|(a, b)| a.0 == b.0 && same_content(&a.1, &b.1).unwrap_or(false))
}

/// The skills in the old app's own folder; `.system` holds none of the user's.
pub(crate) fn skill_entries(source: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(source) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let folder = entry.file_type().is_ok_and(|kind| kind.is_dir());
            name != SYSTEM_SKILLS && (folder || name.ends_with(".md"))
        })
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Copies each skill whole, so that two versions of one are never mixed: a skill is put in
/// place only once all its files are copied into `staging`.
pub(crate) fn copy_skills(
    source: &Path,
    target: &Path,
    staging: &Path,
    done: &mut BTreeSet<String>,
    report: &mut CopyReport,
    cancelled: &dyn Fn() -> bool,
) {
    for name in skill_entries(source) {
        if cancelled() {
            return;
        }
        let (from, to) = (source.join(&name), target.join(&name));
        let key = format!("skills/{name}");
        if std::fs::symlink_metadata(&to).is_ok() {
            if same_tree(&from, &to) {
                report.same += 1;
                done.insert(key);
            } else {
                report.conflicts.push(name);
            }
            continue;
        }
        if done.contains(&key) {
            report.not_restored += 1;
            continue;
        }
        let work = staging.join(uuid::Uuid::new_v4().simple().to_string());
        let staged = work.join(&name);
        let mut part = CopyReport::default();
        if from.is_file() {
            if let Err(error) = copy_new(&from, &staged) {
                part.failed.push(format!("{name}（{}）", error.kind()));
            }
        } else {
            copy_folder(
                &from,
                &staged,
                &key,
                &mut BTreeSet::new(),
                &mut part,
                cancelled,
            );
        }
        for skipped in &part.skipped.names {
            report.skipped.push(format!("{name}/{skipped}"));
        }
        let placed = if part.failed.count > 0 || cancelled() {
            Err(part.failed.names.join("、"))
        } else {
            std::fs::create_dir_all(target)
                .and_then(|()| std::fs::rename(&staged, &to))
                .map_err(|error| error.kind().to_string())
        };
        match placed {
            Ok(()) => {
                report.copied += 1;
                done.insert(key);
            }
            Err(error) => report.failed.push(format!("{name}（{error}）")),
        }
        let _ = std::fs::remove_dir_all(&work);
    }
}
