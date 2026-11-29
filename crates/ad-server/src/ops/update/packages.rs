//! What an install runs that comes from npm (package.json's `dependencies`): the bundled Codex
//! of GP tasks, and the browser and desktop tools of the built-in MCP servers. A release does
//! not carry them (they are large and per platform); they are installed beside the program.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, anyhow};
use sha2::{Digest as _, Sha256};

/// Inside node_modules, which npm removes before it installs: a failed install leaves none.
const STAMP: &str = "node_modules/.agent-desk-pi-lock";
const INSTALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);

fn lock_hash(root: &Path) -> Option<String> {
    let bytes = std::fs::read(root.join("package-lock.json")).ok()?;
    Some(
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

/// Whether the install's packages are missing or belong to another package-lock.json.
pub fn needed(root: &Path) -> bool {
    let declares = std::fs::read(root.join("package.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|package| {
            package["dependencies"]
                .as_object()
                .is_some_and(|dependencies| !dependencies.is_empty())
        });
    declares && std::fs::read_to_string(root.join(STAMP)).ok() != lock_hash(root)
}

#[derive(Debug)]
pub enum InstallError {
    /// There is no npm on this PC.
    NoNpm,
    Failed(anyhow::Error),
}

/// `npm ci` of what package-lock.json pins, without the development packages. What npm says
/// goes to `output`.
pub async fn install(root: &Path, output: &std::fs::File) -> Result<(), InstallError> {
    let clone = || -> anyhow::Result<Stdio> {
        Ok(output.try_clone().context("cannot write the log")?.into())
    };
    // npm is a .cmd script on Windows; Rust runs it through cmd.exe with safe quoting.
    let mut command = tokio::process::Command::new(if cfg!(windows) { "npm.cmd" } else { "npm" });
    command
        .args(["ci", "--omit=dev", "--no-audit", "--no-fund"])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(clone().map_err(InstallError::Failed)?)
        .stderr(clone().map_err(InstallError::Failed)?)
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(crate::ops::CREATE_NO_WINDOW);
    let mut child = command.spawn().map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => InstallError::NoNpm,
        _ => InstallError::Failed(anyhow!("npm を起動できません: {error}")),
    })?;
    let status = match tokio::time::timeout(INSTALL_TIMEOUT, child.wait()).await {
        Ok(status) => status.context("npm を待てません"),
        Err(_) => {
            // npm runs under cmd.exe.
            if let Some(pid) = child.id() {
                super::process::kill_tree(pid);
            }
            Err(anyhow!("npm ci が終わりません"))
        }
    }
    .map_err(InstallError::Failed)?;
    if !status.success() {
        return Err(InstallError::Failed(anyhow!(
            "npm ci が失敗しました（{status}）"
        )));
    }
    if let Some(hash) = lock_hash(root)
        && let Err(error) = std::fs::write(root.join(STAMP), hash)
    {
        // Only means the next start installs once more.
        tracing::warn!("cannot note the installed packages: {error}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_are_needed_when_missing_or_for_another_lock() {
        let root = std::env::temp_dir().join(format!("ad-packages-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert!(!needed(&root));
        std::fs::write(root.join("package.json"), r#"{"dependencies":{}}"#).unwrap();
        assert!(!needed(&root));
        std::fs::write(root.join("package.json"), r#"{"dependencies":{"a":"1"}}"#).unwrap();
        std::fs::write(root.join("package-lock.json"), "1").unwrap();
        assert!(needed(&root));
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        assert!(needed(&root));
        std::fs::write(root.join(STAMP), lock_hash(&root).unwrap()).unwrap();
        assert!(!needed(&root));
        std::fs::write(root.join("package-lock.json"), "2").unwrap();
        assert!(needed(&root));
        std::fs::remove_dir_all(root).unwrap();
    }
}
