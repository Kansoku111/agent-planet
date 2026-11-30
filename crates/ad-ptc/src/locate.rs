//! Finding Node.js and the engine. Node is required for PTC only and is not bundled
//! (docs/ptc.md): when it is missing, PTC cannot be switched on and the reason is shown.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The Node versions the engine supports, as package.json's `engines` says:
/// `^22.19.0 || >=24.0.0`.
fn supported(major: u64, minor: u64) -> bool {
    (major == 22 && minor >= 19) || major >= 24
}
/// How long a failed check is trusted before Node is looked for again (the user may install
/// it while the app runs).
const RECHECK_AFTER: Duration = Duration::from_secs(30);

/// What starts an engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineSetup {
    pub node: PathBuf,
    /// As `node --version` prints it, without the `v`.
    pub node_version: String,
    /// `ptc/engine/worker.mjs`.
    pub script: PathBuf,
}

/// Looks for Node and the engine once, and again after a failure.
pub struct Locator {
    /// Folders that may hold `ptc/engine/worker.mjs`, in order.
    roots: Vec<PathBuf>,
    /// An explicit Node instead of searching PATH.
    node: Option<PathBuf>,
    found: Mutex<Option<(Instant, Result<EngineSetup, String>)>>,
}

impl Locator {
    /// The engine is looked for beside the executable's parent folders (an install), then in
    /// the source tree this was built from (a development build), like `web/dist`.
    pub fn new() -> Self {
        let mut roots: Vec<PathBuf> = std::env::current_exe()
            .ok()
            .iter()
            .flat_map(|exe| {
                exe.ancestors()
                    .skip(1)
                    .map(Path::to_path_buf)
                    .collect::<Vec<_>>()
            })
            .collect();
        roots.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(".."));
        Self {
            roots,
            node: None,
            found: Mutex::new(None),
        }
    }

    /// Only these folders, and optionally a given Node (tests).
    pub fn with(roots: Vec<PathBuf>, node: Option<PathBuf>) -> Self {
        Self {
            roots,
            node,
            found: Mutex::new(None),
        }
    }

    /// The setup, or the reason PTC cannot be used (shown to the user).
    pub fn setup(&self) -> Result<EngineSetup, String> {
        let mut found = self
            .found
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((at, result)) = found.as_ref()
            && (result.is_ok() || at.elapsed() < RECHECK_AFTER)
        {
            return result.clone();
        }
        let result = self.look();
        *found = Some((Instant::now(), result.clone()));
        result
    }

    fn look(&self) -> Result<EngineSetup, String> {
        let script = self
            .roots
            .iter()
            .map(|root| root.join("ptc").join("engine").join("worker.mjs"))
            .find(|script| script.is_file())
            .ok_or("PTC の実行エンジン（ptc/engine/worker.mjs）が見つかりません。")?;
        let script = dunce::canonicalize(&script).unwrap_or(script);
        if !has_acorn(&script) {
            return Err(
                "PTC の実行エンジンが使うパッケージ（acorn）が見つかりません。アプリのフォルダーで npm install を実行してください。"
                    .into(),
            );
        }
        let node = match &self.node {
            Some(node) => node.clone(),
            None => find_on_path(&std::env::var("PATH").unwrap_or_default()).ok_or(
                "Node.js が見つかりません。PTC を使うには Node.js 22.19 以上を入れてください（PATH から node を探します）。",
            )?,
        };
        let version = node_version(&node)?;
        if !new_enough(&version) {
            return Err(format!(
                "Node.js {version} では PTC を使えません。22.19 以降の 22 か、24 以上を入れてください（{}）。",
                node.display()
            ));
        }
        Ok(EngineSetup {
            node,
            node_version: version,
            script,
        })
    }
}

impl Default for Locator {
    fn default() -> Self {
        Self::new()
    }
}

/// Node resolves `import 'acorn'` from the engine's folder upwards.
fn has_acorn(script: &Path) -> bool {
    script.ancestors().skip(1).any(|dir| {
        dir.join("node_modules")
            .join("acorn")
            .join("package.json")
            .is_file()
    })
}

fn find_on_path(path: &str) -> Option<PathBuf> {
    let name = if cfg!(windows) { "node.exe" } else { "node" };
    let separator = if cfg!(windows) { ';' } else { ':' };
    path.split(separator)
        .map(|entry| entry.trim().trim_matches('"'))
        // A relative entry would let a file in the workspace pose as Node.
        .filter(|entry| Path::new(entry).is_absolute())
        // Microsoft Store aliases cannot be started under a restricted token.
        .filter(|entry| {
            !entry
                .split(['\\', '/'])
                .any(|part| part.eq_ignore_ascii_case("WindowsApps"))
        })
        .map(|entry| Path::new(entry).join(name))
        .find(|candidate| candidate.is_file())
}

fn node_version(node: &Path) -> Result<String, String> {
    let mut command = std::process::Command::new(node);
    command.arg("--version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console flashes up from the server.
        command.creation_flags(0x0800_0000);
    }
    let output = command.output().map_err(|error| {
        format!(
            "Node.js（{}）を起動できませんでした: {error}",
            node.display()
        )
    })?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    match text.strip_prefix('v') {
        Some(version) if output.status.success() => Ok(version.to_string()),
        _ => Err(format!(
            "Node.js（{}）の版を読めませんでした: {text}",
            node.display()
        )),
    }
}

fn new_enough(version: &str) -> bool {
    let mut parts = version
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    supported(major, minor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_from_22_19_are_accepted() {
        assert!(new_enough("22.19.0"));
        assert!(new_enough("24.1.0"));
        assert!(!new_enough("22.18.9"));
        assert!(!new_enough("20.11.1"));
        assert!(!new_enough("23.5.0"));
        assert!(!new_enough("garbage"));
    }

    #[test]
    fn a_missing_engine_is_a_reason_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let locator = Locator::with(vec![dir.path().to_path_buf()], None);
        assert!(locator.setup().unwrap_err().contains("worker.mjs"));
        std::fs::create_dir_all(dir.path().join("ptc").join("engine")).unwrap();
        std::fs::write(dir.path().join("ptc").join("engine").join("worker.mjs"), "").unwrap();
        // The failure is kept for a while rather than searched again on every question.
        assert!(locator.setup().unwrap_err().contains("worker.mjs"));
        let fresh = Locator::with(vec![dir.path().to_path_buf()], None);
        assert!(fresh.setup().unwrap_err().contains("acorn"));
    }

    #[test]
    fn relative_and_store_entries_on_path_are_skipped() {
        assert_eq!(find_on_path("relative;.\\bin"), None);
        if cfg!(windows) {
            let store = r"C:\Users\x\AppData\Local\Microsoft\WindowsApps";
            assert_eq!(find_on_path(store), None);
        }
    }
}
