//! Moving the old app's "My PC" paths into this app's, so that no imported task works inside
//! the old data folder (docs/spec/data-formats.md 4.1).

use std::path::{Path, PathBuf};

use crate::source::{OldHome, real_path};

const MY_PC: &str = "my-pc";
/// The names the old app gives its data folder by default.
const OLD_HOME_NAMES: [&str; 2] = ["AgentDesk", "agent-desk"];

fn parts(text: &str) -> Vec<&str> {
    text.split(|c| c == '/' || (cfg!(windows) && c == '\\'))
        .filter(|part| !part.is_empty() && *part != ".")
        .collect()
}

fn same_part(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

/// What of `path` follows `prefix`, when `path` is `prefix` or inside it.
fn below<'a>(prefix: &str, path: &'a str) -> Option<Vec<&'a str>> {
    let (prefix, path) = (parts(prefix), parts(path));
    if prefix.is_empty() || path.len() < prefix.len() || path.contains(&"..") {
        return None;
    }
    prefix
        .iter()
        .zip(&path)
        .all(|(a, b)| same_part(a, b))
        .then(|| path[prefix.len()..].to_vec())
}

/// Whether `inner` is `outer` or inside it.
pub(crate) fn contains(outer: &Path, inner: &Path) -> bool {
    below(&outer.to_string_lossy(), &inner.to_string_lossy()).is_some()
}

/// Where a saved path is, seen from the import.
#[derive(Clone, Debug, PartialEq)]
pub enum Place {
    /// In an old "My PC": it moves to this path in this app's.
    MyPc(String),
    /// Elsewhere in an old data folder, which this app must not work in.
    InsideOldData,
    Elsewhere,
}

#[derive(Clone, Debug)]
pub struct PathMap {
    old_homes: Vec<String>,
    old_my_pcs: Vec<String>,
    new_my_pc: PathBuf,
    /// "My PC" folders of other old data folders that saved paths name.
    others: Vec<String>,
}

impl PathMap {
    /// `saved` are the paths the old data names. One of them may name the "My PC" of the
    /// folder the chosen one was copied from, or the chosen one spelled differently.
    pub fn new<'a>(old: &OldHome, new_my_pc: &Path, saved: impl Iterator<Item = &'a str>) -> Self {
        let own = [old.path(), old.real_path()];
        let mut map = PathMap {
            old_homes: Vec::new(),
            old_my_pcs: Vec::new(),
            new_my_pc: new_my_pc.to_path_buf(),
            others: Vec::new(),
        };
        for home in own {
            map.add_home(&home.to_string_lossy(), &home.join(MY_PC).to_string_lossy());
        }
        let own_my_pc = real_path(&old.real_path().join(MY_PC));
        for text in saved {
            let path = Path::new(text);
            for folder in path.ancestors() {
                let is_my_pc = folder
                    .file_name()
                    .is_some_and(|name| same_part(&name.to_string_lossy(), MY_PC));
                let Some(home) = folder.parent().filter(|_| is_my_pc) else {
                    continue;
                };
                let home_text = home.to_string_lossy();
                if map
                    .old_homes
                    .iter()
                    .any(|known| below(known, &home_text).is_some_and(|rest| rest.is_empty()))
                {
                    continue;
                }
                let respelled = folder.is_dir() && real_path(folder) == own_my_pc;
                // Another old data folder: one that is still there, or one that was moved
                // away from the old app's usual place (and the chosen folder is its copy).
                let other = home.join("dsh-home").is_dir()
                    || (!home.exists()
                        && home.file_name().is_some_and(|name| {
                            OLD_HOME_NAMES
                                .iter()
                                .any(|usual| same_part(&name.to_string_lossy(), usual))
                        }));
                if respelled || other {
                    map.add_home(&home_text, &folder.to_string_lossy());
                    if !respelled {
                        map.others.push(folder.to_string_lossy().into_owned());
                    }
                }
            }
        }
        map
    }

    fn add_home(&mut self, home: &str, my_pc: &str) {
        for (list, value) in [(&mut self.old_homes, home), (&mut self.old_my_pcs, my_pc)] {
            if !list.iter().any(|known| known == value) {
                list.push(value.to_owned());
            }
        }
    }

    pub fn new_my_pc(&self) -> &Path {
        &self.new_my_pc
    }

    /// "My PC" folders the saved paths name besides the chosen folder's. Their files are
    /// not copied: only the chosen folder is read.
    pub fn other_my_pcs(&self) -> &[String] {
        &self.others
    }

    pub fn place(&self, text: &str) -> Place {
        if let Some(moved) = self.moved(text) {
            return Place::MyPc(moved);
        }
        let inside = |text: &str| {
            self.old_homes
                .iter()
                .any(|home| below(home, text).is_some())
        };
        if inside(text) {
            return Place::InsideOldData;
        }
        // Spelled through a link or a short name.
        let path = Path::new(text);
        if path.exists() {
            let real = real_path(path).to_string_lossy().into_owned();
            if let Some(moved) = self.moved(&real) {
                return Place::MyPc(moved);
            }
            if inside(&real) {
                return Place::InsideOldData;
            }
        }
        Place::Elsewhere
    }

    fn moved(&self, text: &str) -> Option<String> {
        let rest = self
            .old_my_pcs
            .iter()
            .find_map(|my_pc| below(my_pc, text))?;
        let mut path = self.new_my_pc.clone();
        path.extend(rest);
        Some(path.to_string_lossy().into_owned())
    }

    /// `text` with the old "My PC" folders it mentions (with either slash) moved.
    pub fn rewrite_text(&self, text: &str) -> String {
        let new = self.new_my_pc.to_string_lossy().into_owned();
        let mut spellings: Vec<(String, String)> = Vec::new();
        for old in &self.old_my_pcs {
            spellings.push((old.clone(), new.clone()));
            if cfg!(windows) {
                spellings.push((old.replace('\\', "/"), new.replace('\\', "/")));
            }
        }
        // The longest first, so that a folder is not taken for the start of another.
        spellings.sort_by_key(|(old, _)| std::cmp::Reverse(old.len()));
        let mut result = String::with_capacity(text.len());
        let mut at = 0;
        'text: while at < text.len() {
            for (old, new) in &spellings {
                let end = at + old.len();
                let found = text.get(at..end).is_some_and(|part| {
                    if cfg!(windows) {
                        part.eq_ignore_ascii_case(old)
                    } else {
                        part == old
                    }
                });
                if found && ends_a_name(&text[end..]) {
                    result.push_str(new);
                    at = end;
                    continue 'text;
                }
            }
            let next = text[at..].chars().next().map_or(1, char::len_utf8);
            result.push_str(&text[at..at + next]);
            at += next;
        }
        result
    }
}

/// Whether a folder name that ends before `rest` really ends there (not `my-pc-2`).
fn ends_a_name(rest: &str) -> bool {
    let mut chars = rest.chars();
    match chars.next() {
        None => true,
        Some(c) if c.is_ascii_alphanumeric() || c == '-' || c == '_' => false,
        // `my-pc.old` is another folder; "…\my-pc." ends a sentence.
        Some('.') => !chars.next().is_some_and(|c| c.is_ascii_alphanumeric()),
        Some(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn my_pc_paths_move_and_other_old_paths_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("AgentDesk");
        let copied_from = root.path().join("Original");
        std::fs::create_dir_all(old.join("dsh-home")).unwrap();
        std::fs::create_dir_all(old.join("my-pc/sub")).unwrap();
        std::fs::create_dir_all(copied_from.join("dsh-home")).unwrap();
        let new = root.path().join("new");
        std::fs::create_dir_all(&new).unwrap();
        let opened = OldHome::open(&old.to_string_lossy(), &new).unwrap();
        let text = |path: PathBuf| path.to_string_lossy().into_owned();
        let saved = [
            text(copied_from.join("my-pc")),
            text(root.path().join("gone").join("AgentDesk").join("my-pc")),
            // A project of the user's that merely has a folder of this name.
            text(root.path().join("project").join("my-pc")),
        ];
        let my_pc = new.join("my-pc");
        let map = PathMap::new(&opened, &my_pc, saved.iter().map(String::as_str));

        assert_eq!(
            map.place(&text(old.join("my-pc"))),
            Place::MyPc(text(my_pc.clone()))
        );
        assert_eq!(
            map.place(&text(old.join("my-pc").join("sub"))),
            Place::MyPc(text(my_pc.join("sub")))
        );
        for moved in &saved[..2] {
            assert_eq!(
                map.place(moved),
                Place::MyPc(text(my_pc.clone())),
                "{moved}"
            );
        }
        assert_eq!(map.place(&saved[2]), Place::Elsewhere);
        assert_eq!(map.other_my_pcs().len(), 2);
        assert_eq!(map.place(&text(old.join("threads"))), Place::InsideOldData);
        assert_eq!(
            map.place(&text(copied_from.join("runtime-cwd"))),
            Place::InsideOldData
        );
        assert_eq!(map.place(&text(root.path().join("x"))), Place::Elsewhere);
        if cfg!(windows) {
            let upper = text(old.join("my-pc")).to_uppercase().replace('\\', "/");
            assert_eq!(map.place(&upper), Place::MyPc(text(my_pc.clone())));
        }

        let old_pc = text(old.join("my-pc"));
        let said = format!(
            "{old_pc}{0}a.txt と {old_pc}-backup と {old_pc}.",
            std::path::MAIN_SEPARATOR
        );
        let new_pc = text(my_pc);
        assert_eq!(
            map.rewrite_text(&said),
            format!(
                "{new_pc}{0}a.txt と {old_pc}-backup と {new_pc}.",
                std::path::MAIN_SEPARATOR
            )
        );
        assert_eq!(map.rewrite_text("日本語の文章"), "日本語の文章");
    }
}
