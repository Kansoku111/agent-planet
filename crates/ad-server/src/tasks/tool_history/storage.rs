//! One atomic file per result. The filename is both the lookup key and the ordering for
//! recent-first search: there is no second index to reconcile after a crash.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ad_core::{ContentBlock, fs::FileAccess};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::tasks::lock;

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FILES: usize = 2048;
const MAX_ENTRY: u64 = 6 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct Entry {
    pub tool: String,
    pub failed: bool,
    pub exit: Option<i64>,
    pub source: Option<String>,
    pub text: String,
    pub images: Vec<ContentBlock>,
}

#[derive(Clone)]
pub(super) struct Files {
    dir: PathBuf,
    // Only one turn can run per session. Its parallel tools share this budget; restart or
    // the next turn recounts actual files (including any orphan after an interrupted write).
    usage: Arc<Mutex<Option<(usize, u64)>>>,
}

fn valid_id(id: &str) -> bool {
    id.len() == 20 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn directory(path: &Path) -> Result<bool> {
    // Neither a damaged task folder nor a link may redirect recall or recursive removal.
    for part in [path.parent().expect("tool-history parent"), path] {
        match fs::symlink_metadata(part) {
            Ok(meta) => ensure!(meta.is_dir() && !linked(&meta), "not a history directory"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

fn linked(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT also covers junctions.
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

pub(crate) fn delete(dir: &Path) -> Result<()> {
    if directory(dir)? {
        fs::remove_dir_all(dir)?;
    }
    Ok(())
}

impl Files {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            usage: Arc::default(),
        }
    }

    fn occupied(&self) -> Result<(usize, u64)> {
        let mut used = (0, 0u64);
        if directory(&self.dir)? {
            for file in fs::read_dir(&self.dir)? {
                let meta = fs::symlink_metadata(file?.path())?;
                used.0 += 1;
                used.1 = used.1.saturating_add(meta.len());
                if used.0 >= MAX_FILES || used.1 >= MAX_BYTES {
                    break;
                }
            }
        }
        Ok(used)
    }

    pub fn save(&self, entry: &mut Entry) -> Result<String> {
        let mut usage = lock(&self.usage);
        let (count, used) = match *usage {
            Some(used) => {
                directory(&self.dir)?;
                used
            }
            None => self.occupied()?,
        };
        // Archive order, not a file revision or a worker-local cell number (the REPL can
        // restart). Reuse the quota count under the same lock, with no second index.
        if entry.tool == "js"
            && let Some(source) = &mut entry.source
        {
            *source = format!("#{} inputs: {source}", count + 1);
        }
        let bytes = serde_json::to_vec(entry)?;
        let size = bytes.len() as u64;
        ensure!(size <= MAX_ENTRY, "result too large");
        // Don't expire a file out from underneath an existing reference. Above the quota,
        // keep the next result in context and let normal compaction handle it.
        ensure!(
            count < MAX_FILES && used.saturating_add(size) <= MAX_BYTES,
            "history full"
        );
        let id = format!(
            "{:012x}{:08x}",
            ad_core::now_ms(),
            uuid::Uuid::new_v4().as_fields().0
        );
        let path = self.dir.join(format!("{id}.json"));
        ensure!(
            matches!(fs::symlink_metadata(&path), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
            "history ID taken"
        );
        ad_core::fs::write_atomic(&path, &bytes, FileAccess::OwnerOnly)?;
        *usage = Some((count + 1, used + size));
        Ok(id)
    }

    pub fn load(&self, id: &str) -> Result<Entry> {
        ensure!(valid_id(id) && directory(&self.dir)?, "no such result");
        let path = self.dir.join(format!("{id}.json"));
        let meta = fs::symlink_metadata(&path)?;
        ensure!(
            meta.is_file() && !linked(&meta) && meta.len() <= MAX_ENTRY,
            "invalid result"
        );
        let entry: Entry = serde_json::from_slice(&fs::read(path)?)?;
        ensure!(
            entry
                .images
                .iter()
                .all(|block| matches!(block, ContentBlock::Image { .. })),
            "invalid image"
        );
        Ok(entry)
    }

    pub fn ids(&self) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        if directory(&self.dir)? {
            for file in fs::read_dir(&self.dir)?.take(MAX_FILES) {
                if let Some(id) = file?
                    .file_name()
                    .to_str()
                    .and_then(|s| s.strip_suffix(".json"))
                    && valid_id(id)
                {
                    ids.push(id.to_owned());
                }
            }
            ids.sort_unstable_by(|a, b| b.cmp(a));
        }
        Ok(ids)
    }
}
