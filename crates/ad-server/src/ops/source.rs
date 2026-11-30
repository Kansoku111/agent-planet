//! Running from a source checkout. Windows keeps a running program's file locked, so `cargo
//! build` could not replace the program while the app runs from it. `launch` therefore runs a
//! copy in the data folder (`app-run/ad-server.exe`), and "build and restart" (`app.restart`)
//! builds the checkout's program anew, then starts it the same way.
//!
//! The copy keeps one name rather than one per start: the firewall rule for phones and the
//! hooks Claude Code was given name the program by its path, and they stay good across
//! restarts that way. Only when that file is still in use by an older server (a launch while it
//! runs) is a copy with a time in its name made, which a later launch removes.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

use crate::instance::{read_json, write_json};

pub const FOLDER: &str = "app-run";
const SOURCE_FILE: &str = "source.json";
const PROGRAM_STEM: &str = "ad-server";
/// What a restart keeps of the program it ran, to start again when the new build does not.
const PREVIOUS_STEM: &str = "previous";

fn exe(stem: &str) -> String {
    format!("{stem}{}", std::env::consts::EXE_SUFFIX)
}

/// The checkout a program was built in, and where its build lands.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceRun {
    /// `<target dir>/<profile>/ad-server.exe`: what `cargo build` writes.
    pub program: PathBuf,
    /// The checkout (`Cargo.toml` and `crates/ad-server`).
    pub root: PathBuf,
    /// The app runs from `program` itself, not from a copy: `cargo build` cannot replace it.
    #[serde(skip)]
    pub direct: bool,
}

impl SourceRun {
    /// `cargo build` for this program's profile, into the target folder it is in (so that a
    /// `CARGO_TARGET_DIR` of the environment does not send the build elsewhere).
    pub fn build_args(&self) -> Vec<String> {
        let profile_dir = self.program.parent();
        let target = profile_dir.and_then(Path::parent);
        let profile = profile_dir
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned());
        let mut args = vec!["build".to_string()];
        match profile.as_deref() {
            Some("debug") => {}
            Some("release") | None => args.push("--release".into()),
            Some(other) => args.extend(["--profile".into(), other.to_string()]),
        }
        args.extend([
            "-p".into(),
            "ad-server".into(),
            "--bin".into(),
            "ad-server".into(),
        ]);
        if let Some(target) = target {
            args.extend(["--target-dir".into(), target.display().to_string()]);
        }
        args
    }
}

/// The checkout `program` was built in: an ancestor with the workspace and this crate. A
/// release (its `release.json`) is never one.
pub fn checkout_of(program: &Path) -> Option<PathBuf> {
    let beside = program.parent()?;
    if beside.join(super::update::release::RELEASE_FILE).is_file() {
        return None;
    }
    // <root>/target/release/ad-server.exe, or deeper with a CARGO_TARGET_DIR inside the root.
    beside
        .ancestors()
        .skip(1)
        .take(4)
        .find(|dir| {
            dir.join("Cargo.toml").is_file()
                && dir
                    .join("crates")
                    .join("ad-server")
                    .join("Cargo.toml")
                    .is_file()
        })
        .map(Path::to_path_buf)
}

fn folder(home: &Path) -> PathBuf {
    home.join(FOLDER)
}

fn same_place(a: &Path, b: &Path) -> bool {
    let normal = |path: &Path| {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if cfg!(windows) {
            PathBuf::from(path.to_string_lossy().to_lowercase())
        } else {
            path
        }
    };
    normal(a) == normal(b)
}

/// Modification time and size: a copy has both of its original.
fn stat(file: &Path) -> Option<(std::time::SystemTime, u64)> {
    let meta = std::fs::metadata(file).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// A copy of `program` to run, in the data folder. The copy keeps the modification time (as
/// the code stamp expects of it). Records the checkout for the server's restart.
pub fn prepare(home: &Path, program: &Path, root: &Path) -> anyhow::Result<PathBuf> {
    let folder = folder(home);
    std::fs::create_dir_all(&folder).context("cannot create the app-run folder")?;
    write_json(
        &folder.join(SOURCE_FILE),
        &SourceRun {
            program: program.to_path_buf(),
            root: root.to_path_buf(),
            direct: false,
        },
    )?;
    let copy = folder.join(exe(PROGRAM_STEM));
    if stat(&copy).is_some() && stat(&copy) == stat(program) {
        // Already this build, perhaps running.
        return Ok(copy);
    }
    let fresh = folder.join(format!("{}.new", exe(PROGRAM_STEM)));
    std::fs::copy(program, &fresh).with_context(|| format!("cannot copy {}", program.display()))?;
    // The server before may take a moment to end, and its built-in MCP servers run from it.
    for attempt in 0..20 {
        match std::fs::rename(&fresh, &copy) {
            Ok(()) => return Ok(copy),
            Err(_) if attempt < 19 => std::thread::sleep(Duration::from_millis(250)),
            Err(_) => {}
        }
    }
    // Still in use by a server that runs on: this start waits for it under another name.
    let other = folder.join(exe(&format!("{PROGRAM_STEM}-{}", ad_core::now_ms())));
    std::fs::rename(&fresh, &other)
        .with_context(|| format!("cannot copy {}", program.display()))?;
    Ok(other)
}

/// Removes the copies other than `keep`. One still running stays (Windows refuses), for a
/// later launch to remove.
pub fn remove_old_copies(home: &Path, keep: &Path) {
    let entries = std::fs::read_dir(folder(home)).into_iter().flatten();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let ours = name.starts_with(PROGRAM_STEM) || name.starts_with(PREVIOUS_STEM);
        if ours && path.is_file() && !same_place(&path, keep) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// How the running program `exe` came from a checkout, if it did: a copy `launch` made (the
/// checkout is in `source.json`), or the checkout's build itself.
pub fn source_run(home: &Path, exe: &Path) -> Option<SourceRun> {
    let in_copies = exe
        .parent()
        .is_some_and(|parent| same_place(parent, &folder(home)));
    if in_copies {
        return read_json::<SourceRun>(&folder(home).join(SOURCE_FILE));
    }
    let root = checkout_of(exe)?;
    Some(SourceRun {
        program: exe.to_path_buf(),
        root,
        direct: true,
    })
}

/// The running build's file, renamed so that `cargo build` can write the program's names
/// anew. Windows lets a running program's file be renamed but not replaced or removed. cargo
/// hard-links `<profile>/ad-server.exe` to `<profile>/deps/ad-server-<hash>.exe`, and rustc
/// removes that one before it links, so both names move.
#[derive(Debug)]
pub struct Aside {
    /// The running program's new name.
    pub running: PathBuf,
    moved: Vec<(PathBuf, PathBuf)>,
}

const ASIDE_MARK: &str = ".running-";

impl Aside {
    /// Moves `program` (the running build) and the names it shares in `deps` aside.
    pub fn take(program: &Path) -> anyhow::Result<Aside> {
        let profile = program.parent().context("本体のフォルダーがわかりません")?;
        let deps = profile.join("deps");
        // What earlier restarts moved aside, now that it no longer runs.
        for dir in [profile, deps.as_path()] {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if entry.file_name().to_string_lossy().contains(ASIDE_MARK) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        let stem = program
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| PROGRAM_STEM.into());
        let own = stat(program);
        let mut names = vec![program.to_path_buf()];
        // A hard link has its original's time and size.
        names.extend(
            std::fs::read_dir(&deps)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    name.starts_with(&format!("{stem}-"))
                        && name.ends_with(std::env::consts::EXE_SUFFIX)
                        && own.is_some()
                        && stat(path) == own
                }),
        );
        let mark = format!("{ASIDE_MARK}{}", ad_core::now_ms());
        let mut aside = Aside {
            running: program.to_path_buf(),
            moved: Vec::new(),
        };
        for name in names {
            let mut moved = name.clone().into_os_string();
            moved.push(&mark);
            let moved = PathBuf::from(moved);
            if let Err(error) = std::fs::rename(&name, &moved) {
                aside.restore();
                return Err(error).with_context(|| format!("{} を退避できません", name.display()));
            }
            if name == program {
                aside.running = moved.clone();
            }
            aside.moved.push((name, moved));
        }
        Ok(aside)
    }

    /// Puts the names back where the build did not write them anew.
    pub fn restore(&self) {
        for (name, moved) in &self.moved {
            if !name.exists() {
                let _ = std::fs::rename(moved, name);
            }
        }
    }
}

/// A copy of the running program, to start again if the new build does not.
pub fn keep_previous(home: &Path, exe: &Path) -> anyhow::Result<PathBuf> {
    let folder = folder(home);
    std::fs::create_dir_all(&folder).context("cannot create the app-run folder")?;
    let previous = folder.join(exe_name_previous());
    std::fs::copy(exe, &previous).context("今の版の本体を写せません")?;
    Ok(previous)
}

fn exe_name_previous() -> String {
    exe(&format!("{PREVIOUS_STEM}-{}", ad_core::now_ms()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder_for(label: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("ad-source-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn write(file: &Path, text: &str) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    fn checkout(base: &Path) -> (PathBuf, PathBuf) {
        let root = base.join("src");
        write(&root.join("Cargo.toml"), "");
        write(&root.join("crates/ad-server/Cargo.toml"), "");
        let program = root.join("target/release").join(exe(PROGRAM_STEM));
        write(&program, "build 1");
        (root, program)
    }

    #[test]
    fn a_checkout_s_build_is_found_and_a_release_is_not() {
        let base = folder_for("find");
        let (root, program) = checkout(&base);
        assert_eq!(checkout_of(&program), Some(root.clone()));
        let deeper = root.join("target/restart/debug").join(exe(PROGRAM_STEM));
        write(&deeper, "");
        assert_eq!(checkout_of(&deeper), Some(root.clone()));
        write(&root.join("target/release/release.json"), "{}");
        assert_eq!(checkout_of(&program), None);
        assert_eq!(checkout_of(&base.join("elsewhere").join("x.exe")), None);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn the_build_goes_where_the_program_came_from() {
        let run = |program: &str| SourceRun {
            program: PathBuf::from(program),
            root: PathBuf::from("/src"),
            direct: false,
        };
        let release = run("/src/target/release/ad-server.exe").build_args();
        assert_eq!(
            release,
            [
                "build",
                "--release",
                "-p",
                "ad-server",
                "--bin",
                "ad-server",
                "--target-dir",
                &Path::new("/src/target").display().to_string()
            ]
        );
        assert!(
            !run("/t/debug/ad-server.exe")
                .build_args()
                .contains(&"--release".to_string())
        );
        let custom = run("/t/fast/ad-server.exe").build_args();
        assert_eq!(&custom[1..3], ["--profile", "fast"]);
    }

    #[test]
    fn launch_runs_a_copy_and_removes_the_older_ones() {
        let base = folder_for("copy");
        let home = base.join("home");
        let (root, program) = checkout(&base);
        // What earlier starts and restarts left.
        let stale = [
            folder(&home).join(exe(&format!("{PROGRAM_STEM}-1"))),
            folder(&home).join(exe(&format!("{PREVIOUS_STEM}-1"))),
            folder(&home).join(format!("{}.new", exe(PROGRAM_STEM))),
        ];
        for file in &stale {
            write(file, "old");
        }
        let copy = prepare(&home, &program, &root).unwrap();
        assert_eq!(copy, folder(&home).join(exe(PROGRAM_STEM)));
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "build 1");
        assert_eq!(stat(&copy), stat(&program));
        remove_old_copies(&home, &copy);
        for file in &stale {
            assert!(!file.exists(), "{}", file.display());
        }
        assert!(copy.exists());

        let run = source_run(&home, &copy).unwrap();
        assert_eq!(
            (run.program.clone(), run.root.clone(), run.direct),
            (program.clone(), root.clone(), false)
        );
        // Run from the build itself, cargo could not replace it.
        assert!(source_run(&home, &program).unwrap().direct);
        assert_eq!(source_run(&home, &base.join("x.exe")), None);

        // A new build replaces the copy; an unchanged one leaves it.
        let before = stat(&copy);
        assert_eq!(prepare(&home, &program, &root).unwrap(), copy);
        assert_eq!(stat(&copy), before);
        std::thread::sleep(Duration::from_millis(20));
        write(&program, "build 2");
        assert_eq!(prepare(&home, &program, &root).unwrap(), copy);
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "build 2");

        let previous = keep_previous(&home, &copy).unwrap();
        assert_eq!(std::fs::read_to_string(&previous).unwrap(), "build 2");
        remove_old_copies(&home, &copy);
        assert!(!previous.exists());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_running_build_moves_aside_with_its_hard_link() {
        let base = folder_for("aside");
        let (_, program) = checkout(&base);
        let deps = program.parent().unwrap().join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        let linked = deps.join(exe(&format!("{PROGRAM_STEM}-abc")));
        std::fs::hard_link(&program, &linked).unwrap();
        let other = deps.join(exe(&format!("{PROGRAM_STEM}-def")));
        write(&other, "another build");

        let aside = Aside::take(&program).unwrap();
        assert!(!program.exists() && !linked.exists());
        assert!(other.exists());
        assert_eq!(std::fs::read_to_string(&aside.running).unwrap(), "build 1");
        // A failed build: the names come back.
        aside.restore();
        assert!(program.exists() && linked.exists());

        // A build wrote them anew: the old file stays aside, until the next restart.
        let aside = Aside::take(&program).unwrap();
        write(&program, "build 2");
        aside.restore();
        assert_eq!(std::fs::read_to_string(&program).unwrap(), "build 2");
        assert!(aside.running.exists());
        Aside::take(&program).unwrap();
        assert!(!aside.running.exists());
        std::fs::remove_dir_all(base).unwrap();
    }
}
