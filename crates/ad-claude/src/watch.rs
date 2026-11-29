//! Tells the windows showing a task as chat that its conversation file changed,
//! so they read it at once instead of at their next poll (the old
//! server/conversation-watch.js). The polls stay: they are how a window says it
//! is still looking, and the fallback. The file is checked by its size and time
//! while anyone looks, which needs no file-system watcher and survives a file
//! being replaced.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

/// How often the watched files are checked.
pub const CHECK_EVERY: Duration = Duration::from_millis(100);
/// A viewer that has not read for this long (a closed or hidden window, another
/// task) gets no more notices.
pub const VIEWER_FOR: Duration = Duration::from_secs(15);

type Stamp = Option<(u64, Option<SystemTime>)>;

fn stamp(file: &Path) -> Stamp {
    let stat = std::fs::metadata(file).ok()?;
    Some((stat.len(), stat.modified().ok()))
}

struct Watched<V> {
    file: PathBuf,
    stamp: Stamp,
    viewers: HashMap<u64, (V, Instant)>,
}

/// The conversation files someone looks at, by task.
pub struct Watchers<V> {
    watched: Mutex<HashMap<String, Watched<V>>>,
}

impl<V> Default for Watchers<V> {
    fn default() -> Self {
        Watchers {
            watched: Mutex::new(HashMap::new()),
        }
    }
}

impl<V: Clone> Watchers<V> {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Watched<V>>> {
        self.watched.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Viewer `viewer` is about to read the task's conversation in `file`.
    pub fn see(&self, task: &str, file: &Path, key: u64, viewer: V, now: Instant) {
        let mut watched = self.lock();
        // Another conversation file (a new session) is followed instead.
        if watched.get(task).is_some_and(|entry| entry.file != file) {
            watched.remove(task);
        }
        let entry = watched.entry(task.to_string()).or_insert_with(|| Watched {
            file: file.to_path_buf(),
            stamp: stamp(file),
            viewers: HashMap::new(),
        });
        entry.viewers.insert(key, (viewer, now));
    }

    /// Whom to tell now, with the task that changed.
    pub fn check(&self, now: Instant) -> Vec<(V, String)> {
        let mut notices = Vec::new();
        self.lock().retain(|task, entry| {
            entry
                .viewers
                .retain(|_, (_, read)| now.saturating_duration_since(*read) <= VIEWER_FOR);
            if entry.viewers.is_empty() {
                return false;
            }
            let current = stamp(&entry.file);
            if current != entry.stamp {
                entry.stamp = current;
                notices.extend(
                    entry
                        .viewers
                        .values()
                        .map(|(viewer, _)| (viewer.clone(), task.clone())),
                );
            }
            true
        });
        notices
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// The task is gone.
    pub fn drop_task(&self, task: &str) {
        self.lock().remove(task);
    }

    /// A window went away.
    pub fn drop_viewer(&self, key: u64) {
        self.lock().retain(|_, entry| {
            entry.viewers.remove(&key);
            !entry.viewers.is_empty()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewers_hear_of_changes_while_they_keep_reading() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.jsonl");
        std::fs::write(&file, "1").unwrap();
        let other = dir.path().join("b.jsonl");
        let watchers = Watchers::<&str>::default();
        let now = Instant::now();
        watchers.see("t", &file, 1, "one", now);
        watchers.see("t", &file, 2, "two", now + Duration::from_secs(10));
        assert!(watchers.check(now).is_empty());
        std::fs::write(&file, "12").unwrap();
        let mut told = watchers.check(now + Duration::from_secs(1));
        told.sort();
        assert_eq!(told, [("one", "t".to_string()), ("two", "t".to_string())]);
        assert!(watchers.check(now + Duration::from_secs(1)).is_empty());
        // The first viewer stopped reading.
        std::fs::write(&file, "123").unwrap();
        assert_eq!(
            watchers.check(now + Duration::from_secs(20)),
            [("two", "t".to_string())]
        );
        // A new file is followed from its current state; its creation tells.
        watchers.see("t", &other, 2, "two", now + Duration::from_secs(20));
        std::fs::write(&file, "1234").unwrap();
        assert!(watchers.check(now + Duration::from_secs(20)).is_empty());
        std::fs::write(&other, "x").unwrap();
        assert_eq!(watchers.check(now + Duration::from_secs(21)).len(), 1);
        watchers.drop_viewer(2);
        assert!(watchers.is_empty());
        watchers.see("t", &other, 2, "two", now);
        watchers.drop_task("t");
        assert!(watchers.is_empty());
    }
}
