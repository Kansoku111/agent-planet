//! The outside programs the desktop tool uses. Never search the task's working folder, which
//! must not be able to plant a program that Agent Planet then runs.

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

/// Node from `AGENT_PLANET_NODE` or the absolute entries of `PATH`.
pub fn node() -> Option<PathBuf> {
    if let Some(file) = named("AGENT_PLANET_NODE") {
        return file.is_file().then_some(file);
    }
    let name = if cfg!(windows) { "node.exe" } else { "node" };
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|file| file.is_file())
}
