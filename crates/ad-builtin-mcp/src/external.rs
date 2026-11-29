//! The outside programs the built-in tools use: Node, the npm packages of the browser and
//! desktop tools, and Chrome. None is ever looked for in a task's working folder, which
//! must not be able to plant a program that Agent Desk then runs.

use std::path::{Path, PathBuf};

/// How far above the executable `node_modules` is looked for: beside it in an installed
/// app, or at the repository root above `target/<name>/debug`. Not up to the drive root.
const EXE_ANCESTORS: usize = 5;

/// An environment override that names a file, else None.
fn named(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// `node_modules/<relative>` of the app, or the file `variable` names.
pub fn package_file(variable: &str, relative: &str) -> Option<PathBuf> {
    if let Some(file) = named(variable) {
        return file.is_file().then_some(file);
    }
    let exe = std::env::current_exe().ok();
    let beside_exe = exe
        .iter()
        .flat_map(|exe| exe.ancestors().skip(1).take(EXE_ANCESTORS));
    // The source tree this was built from, for development builds.
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .into_iter();
    beside_exe
        .chain(source)
        .map(|dir| dir.join("node_modules").join(relative))
        .find(|file| file.is_file())
}

/// Node from `AGENT_DESK_PI_NODE` or the absolute entries of `PATH`.
pub fn node() -> Option<PathBuf> {
    if let Some(file) = named("AGENT_DESK_PI_NODE") {
        return file.is_file().then_some(file);
    }
    let name = if cfg!(windows) { "node.exe" } else { "node" };
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|file| file.is_file())
}

/// An installed Chromium browser; Chrome before Edge, as the old app's browser tool did.
pub fn chrome() -> Option<PathBuf> {
    if let Some(file) = named("AGENT_DESK_PI_CHROME") {
        return file.is_file().then_some(file);
    }
    let candidates: Vec<PathBuf> = if cfg!(windows) {
        [
            ("ProgramFiles", r"Google\Chrome\Application\chrome.exe"),
            ("LOCALAPPDATA", r"Google\Chrome\Application\chrome.exe"),
            (
                "ProgramFiles(x86)",
                r"Microsoft\Edge\Application\msedge.exe",
            ),
            ("ProgramFiles", r"Microsoft\Edge\Application\msedge.exe"),
        ]
        .into_iter()
        .filter_map(|(variable, rest)| Some(PathBuf::from(std::env::var_os(variable)?).join(rest)))
        .collect()
    } else if cfg!(target_os = "macos") {
        [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ]
        .map(PathBuf::from)
        .to_vec()
    } else {
        [
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/microsoft-edge",
        ]
        .map(PathBuf::from)
        .to_vec()
    };
    candidates.into_iter().find(|candidate| candidate.is_file())
}
