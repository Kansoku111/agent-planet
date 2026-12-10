//! Path resolution and the write permission check.
//!
//! A model-supplied path has two forms. The *spelled* path is the absolute form
//! of what the model wrote. The *real* path is where the operating system would
//! actually go: every symlink and junction followed, including a dangling link
//! at the end, with the not-yet-created tail appended. Permission checks look
//! at the real path and writes go to that same real path, so what was checked
//! is what gets written.

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use ad_core::{PermissionMode, ToolContext};

use crate::Failure;

/// Same limit as Linux's symlink loop detection.
const MAX_LINK_HOPS: u32 = 40;
/// Folders a path may still have to create. Far more than any real write needs; it keeps a
/// path of thousands of missing folders, each probed in turn, from taking long.
const MAX_MISSING_LEVELS: usize = 1024;

fn expand_home(path: &str) -> PathBuf {
    let rest = if path == "~" {
        Some("")
    } else {
        path.strip_prefix("~/").or_else(|| {
            if cfg!(windows) {
                path.strip_prefix("~\\")
            } else {
                None
            }
        })
    };
    match (rest, std::env::home_dir()) {
        (Some(""), Some(home)) => home,
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

/// Drops `.` and applies `..` textually, as Windows itself does before it
/// looks at the file system.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // At a root there is nothing to pop and `..` stays at the root.
                let popped = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if popped {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The spelled path of a model-supplied path, relative to `cwd`.
pub(crate) fn spell(cwd: &Path, requested: &str) -> Result<PathBuf, Failure> {
    if requested.contains('\0') {
        return Err("path must not contain a NUL character".into());
    }
    let path = expand_home(requested);
    #[cfg(windows)]
    let path = anchor_drive_relative(cwd, path)?;
    let joined = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    // On POSIX the kernel resolves `link/..` through the link, so a spelling
    // with `..` is left for it to resolve.
    if cfg!(not(windows)) && joined.components().any(|part| part == Component::ParentDir) {
        return Ok(joined);
    }
    Ok(normalize_lexically(&joined))
}

/// `C:file` means "relative to the current directory of drive C". Only the
/// workspace's own drive has a meaningful one here.
#[cfg(windows)]
fn anchor_drive_relative(cwd: &Path, path: PathBuf) -> Result<PathBuf, Failure> {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Ok(path);
    };
    if path.has_root() {
        return Ok(path);
    }
    let same_drive = matches!(
        cwd.components().next(),
        Some(Component::Prefix(own)) if own.as_os_str().eq_ignore_ascii_case(prefix.as_os_str())
    );
    if !same_drive {
        return Err(format!(
            "cannot resolve \"{}\": use an absolute path",
            path.display()
        ));
    }
    Ok(cwd.join(parts.as_path()))
}

/// How a path is shown to the model and the user.
pub(crate) fn show(path: &Path) -> String {
    let text = dunce::simplified(path).display().to_string();
    // dunce leaves network shares in the verbatim form.
    match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => text,
    }
}

/// `path` relative to `base` when it lies inside it, else `path` unchanged.
pub(crate) fn relative_display(path: &Path, base: &Path) -> String {
    match path.strip_prefix(base) {
        Ok(rest) if rest.as_os_str().is_empty() => ".".into(),
        Ok(rest) => rest.display().to_string(),
        Err(_) => show(path),
    }
}

/// The real path of a spelled path. The result is canonical (`\\?\C:\…` on
/// Windows) and is what permission checks and I/O use; [`show`] it for output.
pub(crate) fn real_path(spelled: &Path) -> Result<PathBuf, Failure> {
    resolve_real(spelled, 0)
}

fn resolve_error(path: &Path, reason: impl std::fmt::Display) -> Failure {
    format!("cannot resolve \"{}\": {reason}", show(path))
}

fn resolve_real(path: &Path, hops: u32) -> Result<PathBuf, Failure> {
    // The missing tail is walked up in a loop, not by recursion: a path may name thousands of
    // missing folders, and running out of stack ends the whole app.
    let mut missing: Vec<&Path> = Vec::new();
    let mut at = path;
    let found = loop {
        match std::fs::canonicalize(at) {
            Ok(real) => break real,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) if error.kind() == ErrorKind::NotADirectory => {
                return Err(resolve_error(
                    at,
                    "a parent path segment is not a directory",
                ));
            }
            Err(error) => return Err(resolve_error(at, error)),
        }
        match std::fs::symlink_metadata(at) {
            // A link whose target does not exist yet. Writing through it would
            // create that target, wherever it is, so follow it by hand.
            Ok(info) if info.file_type().is_symlink() => {
                if hops >= MAX_LINK_HOPS {
                    return Err(resolve_error(at, "too many levels of symbolic links"));
                }
                let target = std::fs::read_link(at).map_err(|error| resolve_error(at, error))?;
                // A relative target starts at the link's real folder, which may
                // itself have been reached through a link.
                let base = match at.parent() {
                    Some(parent) => resolve_real(parent, hops + 1)?,
                    None => at.to_path_buf(),
                };
                let next = normalize_lexically(&dunce::simplified(&base).join(target));
                break resolve_real(&next, hops + 1)?;
            }
            Ok(_) => {
                return Err(resolve_error(at, "the path exists but cannot be resolved"));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(resolve_error(at, error)),
        }
        let Some(parent) = at.parent() else {
            return Err(resolve_error(at, "the drive or root does not exist"));
        };
        if at.file_name().is_none() {
            return Err(resolve_error(
                at,
                "parent traversal crosses a missing directory",
            ));
        }
        if missing.len() >= MAX_MISSING_LEVELS {
            return Err(resolve_error(path, "too many missing folders"));
        }
        missing.push(at);
        at = parent;
    };
    // Back down the missing tail, outermost folder first.
    let mut real = found;
    for level in missing.into_iter().rev() {
        match std::fs::metadata(&real) {
            Ok(info) if !info.is_dir() => {
                return Err(resolve_error(
                    level,
                    "a parent path segment is not a directory",
                ));
            }
            _ => {}
        }
        let name = level.file_name().unwrap_or_default();
        check_new_name(name).map_err(|reason| resolve_error(level, reason))?;
        real.push(name);
    }
    Ok(real)
}

/// Canonical Windows paths skip Win32 name normalization, so a name Windows
/// would normally rewrite or refuse would be created literally (and then be
/// hard to delete) or open a stream or device. Refuse such names instead.
fn check_new_name(name: &OsStr) -> Result<(), &'static str> {
    if cfg!(not(windows)) {
        return Ok(());
    }
    let name = name.to_string_lossy();
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("a file name must not end with a dot or a space");
    }
    if name.chars().any(|c| c < ' ' || "<>:\"|?*".contains(c)) {
        return Err("the file name contains a character Windows does not allow");
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix)
            .is_some_and(|rest| matches!(rest, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"))
    };
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || numbered("COM") || numbered("LPT")
    {
        return Err("the file name is a reserved Windows device name");
    }
    Ok(())
}

/// Whether the real path `path` is `root` or lies beneath it. Both must come
/// from [`real_path`]: existing components then carry the on-disk spelling, so
/// an exact component comparison is correct even in case-sensitive folders.
pub(crate) fn is_within(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

/// The same marker dsh printed for a refused file operation.
pub(crate) fn denied(mode: PermissionMode, reason: &str) -> Failure {
    let mode = match mode {
        PermissionMode::ReadOnly => "read-only",
        PermissionMode::WorkspaceWrite => "workspace-write",
        PermissionMode::FullAccess => "full-access",
    };
    format!(
        "[sandbox: file access denied under {mode} mode]\n{reason} This is a permission policy: do not retry another way."
    )
}

/// Refuses a write the permission mode does not allow. `target` is a real path.
pub(crate) fn check_write(ctx: &ToolContext, target: &Path) -> Result<(), Failure> {
    match ctx.mode {
        PermissionMode::FullAccess => Ok(()),
        PermissionMode::ReadOnly => Err(denied(
            ctx.mode,
            "Files cannot be changed in read-only mode.",
        )),
        PermissionMode::WorkspaceWrite => {
            let root = real_path(&spell(&ctx.cwd, ".")?)?;
            if is_within(target, &root) {
                Ok(())
            } else {
                Err(denied(
                    ctx.mode,
                    &format!(
                        "\"{}\" is outside the workspace \"{}\"; only files inside the workspace can be changed.",
                        show(target),
                        show(&root)
                    ),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_missing_tail_is_followed_or_refused_without_recursion() {
        let base = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let deep = |levels: usize| {
            let mut path = base.join(format!("ad-deep-{}", std::process::id()));
            for _ in 0..levels {
                path.push("a");
            }
            path.join("x.txt")
        };
        let missing = deep(MAX_MISSING_LEVELS - 2);
        assert_eq!(real_path(&missing).unwrap(), missing);
        let error = real_path(&deep(10_000)).unwrap_err();
        assert!(error.contains("too many missing folders"), "{error}");
    }

    #[test]
    fn spells_relative_paths_against_cwd() {
        let cwd = std::env::temp_dir();
        assert_eq!(spell(&cwd, "a/./b").unwrap(), cwd.join("a").join("b"));
        assert_eq!(spell(&cwd, ".").unwrap(), normalize_lexically(&cwd));
        if cfg!(windows) {
            assert_eq!(spell(&cwd, "a/x/../b").unwrap(), cwd.join("a").join("b"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_spellings() {
        let cwd = Path::new(r"C:\work\repo");
        assert_eq!(spell(cwd, r"..\..\..\..\x").unwrap(), Path::new(r"C:\x"));
        assert_eq!(spell(cwd, r"\x").unwrap(), Path::new(r"C:\x"));
        assert_eq!(
            spell(cwd, r"c:sub\x").unwrap(),
            Path::new(r"C:\work\repo\sub\x")
        );
        assert!(spell(cwd, r"D:x").is_err());
        assert_eq!(spell(cwd, "D:/x/y").unwrap(), Path::new(r"D:\x\y"));
    }

    #[cfg(windows)]
    #[test]
    fn refuses_names_windows_would_rewrite() {
        for bad in ["a.", "a ", "a:b", "NUL", "com1.txt", "x?"] {
            assert!(check_new_name(OsStr::new(bad)).is_err(), "{bad}");
        }
        for good in [".gitignore", "com10", "nulls.txt", "a b.c"] {
            assert!(check_new_name(OsStr::new(good)).is_ok(), "{good}");
        }
    }
}
