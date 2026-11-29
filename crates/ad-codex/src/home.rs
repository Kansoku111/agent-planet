//! `CODEX_HOME` inside the data folder, never the user's `~/.codex`, and how each of the two
//! app-server processes is configured.
//!
//! - The work server runs GP tasks. Its state persists (`work-state/`).
//! - The account server signs in, reads the usage limits and draws images. Its state is thrown
//!   away when it stops (`runtime-state/<uuid>/`), and it refuses every request to the client.

use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};

/// Features Agent Desk turns off.
pub const DISABLED_FEATURES: [&str; 19] = [
    "apps",
    "browser_use",
    "browser_use_external",
    "computer_use",
    "in_app_browser",
    "multi_agent",
    "plugins",
    "remote_plugin",
    "skill_search",
    "tool_suggest",
    "goals",
    "hooks",
    "realtime_conversation",
    "workspace_dependencies",
    "worktrees",
    "sleep_tool",
    "shell_tool",
    "unified_exec",
    "view_image",
];

/// What GP tasks keep on.
const WORK_FEATURES: [&str; 3] = ["shell_tool", "unified_exec", "view_image"];

const CONFIG: &str = "# Managed by Agent Desk; shared authentication configuration.\ncli_auth_credentials_store = \"file\"\n";

const IMAGE_INSTRUCTIONS: &str = "You create images.\n\
When asked, call the image generation tool exactly once with a detailed prompt, then reply with only: done\n";

/// Which of the two processes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Runtime {
    Work,
    Account,
}

/// The parent environment without anything that points Codex elsewhere: the user's own
/// `CODEX_HOME`, API keys or sign-in.
pub fn codex_environment(
    home: &Path,
    parent: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = parent
        .into_iter()
        .filter(|(name, _)| {
            let name = name.to_string_lossy().to_ascii_uppercase();
            !["CODEX_", "OPENAI_", "CHATGPT_"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
        .collect();
    env.push(("CODEX_HOME".into(), home.as_os_str().to_owned()));
    env.push(("CODEX_MANAGED_BY_NPM".into(), "1".into()));
    env
}

/// A TOML string for a `-c` value: a JSON string is a valid TOML basic string.
fn quoted(path: &Path) -> String {
    serde_json::Value::from(path.to_string_lossy().into_owned()).to_string()
}

/// The command line of one app-server.
pub fn app_server_args(runtime: Runtime, home: &Path, state_dir: &Path) -> Vec<String> {
    let mut values: Vec<String> = Vec::new();
    match runtime {
        Runtime::Work => {
            values.extend(
                DISABLED_FEATURES
                    .iter()
                    .filter(|feature| !WORK_FEATURES.contains(feature))
                    .map(|feature| format!("features.{feature}=false")),
            );
            values.push("features.shell_tool=true".into());
            values.push("features.unified_exec=true".into());
        }
        Runtime::Account => {
            values.extend(
                [
                    "model_reasoning_effort=\"low\"",
                    "project_doc_max_bytes=0",
                    "sandbox_mode=\"read-only\"",
                    "approval_policy=\"never\"",
                ]
                .map(str::to_string),
            );
            values.push(format!(
                "model_instructions_file={}",
                quoted(&home.join("image-instructions.txt"))
            ));
            values.extend(
                DISABLED_FEATURES
                    .iter()
                    .map(|feature| format!("features.{feature}=false")),
            );
            values.push("features.code_mode_host=true".into());
            values.push("features.image_generation=true".into());
        }
    }
    values.push(format!("sqlite_home={}", quoted(state_dir)));
    values.push(format!("log_dir={}", quoted(&state_dir.join("log"))));
    values
        .into_iter()
        .flat_map(|value| ["-c".to_string(), value])
        .chain(["app-server", "--listen", "stdio://"].map(str::to_string))
        .collect()
}

/// The account server's working folder: it has nothing to read.
pub fn empty_cwd(home: &Path) -> PathBuf {
    home.join("empty-cwd")
}

/// Writes the files an app-server needs before it starts.
pub fn prepare(runtime: Runtime, home: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(home)
        .with_context(|| format!("cannot create {}", home.display()))?;
    write_atomic(&home.join("config.toml"), CONFIG.as_bytes())?;
    if runtime == Runtime::Account {
        std::fs::create_dir_all(empty_cwd(home))?;
        write_atomic(
            &home.join("image-instructions.txt"),
            IMAGE_INSTRUCTIONS.as_bytes(),
        )?;
    }
    Ok(())
}

/// Writes `bytes` as `file` so that a crash leaves either the old or the new content.
pub fn write_atomic(file: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = file.parent().context("no parent folder")?;
    std::fs::create_dir_all(parent)?;
    // Unique per write: two writers of one file must not share a temporary.
    let temporary = file.with_file_name(format!(
        "{}.{}.tmp",
        file.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file"),
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut out = options.open(&temporary)?;
        out.write_all(bytes)?;
        out.sync_all()?;
        drop(out);
        rename(&temporary, file)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.with_context(|| format!("cannot write {}", file.display()))
}

/// Windows refuses to replace a file another program (a virus scanner, an indexer) has open for
/// a moment.
fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut wait = std::time::Duration::from_millis(10);
    for _ in 0..6 {
        match std::fs::rename(from, to) {
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                std::thread::sleep(wait);
                wait *= 2;
            }
            other => return other,
        }
    }
    std::fs::rename(from, to)
}

/// Deletes the folder `parent/name`, which Codex filled. Refuses anything that is not a plain
/// folder directly inside `parent` (a link planted there must not lead the deletion out).
pub fn remove_owned_folder(parent: &Path, target: &Path) -> anyhow::Result<()> {
    if target.parent() != Some(parent) || target.file_name().is_none() {
        bail!("Invalid Codex cleanup target");
    }
    let metadata = match std::fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() {
        bail!("Refusing to clean up a link");
    }
    let real_parent = std::fs::canonicalize(parent)?;
    let real_target = std::fs::canonicalize(target)?;
    if real_target.parent() != Some(real_parent.as_path()) {
        bail!("Codex cleanup escaped its folder");
    }
    match std::fs::remove_dir_all(&real_target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => Ok(other?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_cannot_point_codex_elsewhere() {
        let parent = [
            ("PATH", "p"),
            ("CODEX_HOME", "user"),
            ("codex_sandbox", "x"),
            ("OPENAI_API_KEY", "k"),
            ("ChatGPT_Account", "a"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        let env = codex_environment(Path::new("/data/codex-home"), parent);
        let pairs: Vec<(String, String)> = env
            .into_iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        assert_eq!(
            pairs,
            [
                ("PATH", "p"),
                ("CODEX_HOME", "/data/codex-home"),
                ("CODEX_MANAGED_BY_NPM", "1"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
        );
    }

    #[test]
    fn each_server_gets_its_own_policy() {
        let home = Path::new("C:\\data\\codex-home");
        let work = app_server_args(Runtime::Work, home, &home.join("work-state"));
        let joined = work.join(" ");
        assert!(joined.contains("-c features.multi_agent=false"));
        assert!(joined.contains("-c features.shell_tool=true"));
        assert!(!joined.contains("features.shell_tool=false"));
        assert!(!joined.contains("features.view_image=false"));
        assert!(!joined.contains("approval_policy"));
        assert!(joined.ends_with("app-server --listen stdio://"));
        assert!(work.contains(&format!(
            "sqlite_home={}",
            serde_json::json!(home.join("work-state").to_string_lossy())
        )));

        let account = app_server_args(Runtime::Account, home, &home.join("runtime-state/x"));
        let joined = account.join(" ");
        assert!(joined.contains("-c features.shell_tool=false"));
        assert!(joined.contains("-c approval_policy=\"never\""));
        assert!(joined.contains("-c sandbox_mode=\"read-only\""));
        assert!(joined.contains("-c features.image_generation=true"));
    }

    #[test]
    fn cleanup_stays_inside_its_folder() {
        let root = std::env::temp_dir().join(format!("ad-codex-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let parent = root.join("runtime-state");
        std::fs::create_dir_all(parent.join("a/b")).unwrap();
        std::fs::create_dir_all(root.join("keep")).unwrap();
        assert!(remove_owned_folder(&parent, &root.join("keep")).is_err());
        assert!(remove_owned_folder(&parent, &parent.join("..")).is_err());
        assert!(remove_owned_folder(&parent, &parent).is_err());
        remove_owned_folder(&parent, &parent.join("a")).unwrap();
        remove_owned_folder(&parent, &parent.join("a")).unwrap();
        assert!(!parent.join("a").exists());
        assert!(root.join("keep").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
