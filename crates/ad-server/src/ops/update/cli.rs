//! What the update checks share: running one of the user's own programs (Claude Code, agy),
//! and reading the newest version its publisher lists.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use ad_claude::launch::{self, Env};
use anyhow::{Context as _, anyhow, bail};

use super::{process, version};

pub const VERSION_TIMEOUT: Duration = Duration::from_secs(30);
pub const UPDATE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Runs `program`, called `name` in messages; its output. A failure says what it printed:
/// stderr, else stdout.
pub async fn run(
    name: &str,
    program: &Path,
    env: Env,
    args: &[&str],
    timeout: Duration,
) -> anyhow::Result<String> {
    let args = args.iter().map(|arg| arg.to_string()).collect();
    let found = launch::command_for(program, args, &env, &|file| file.is_file())
        .map_err(|error| anyhow!(error))?;
    let mut command = tokio::process::Command::new(&found.program);
    command
        .args(&found.args)
        .env_clear()
        .envs(env.entries().iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(crate::ops::CREATE_NO_WINDOW);
    let child = command
        .spawn()
        .with_context(|| format!("{name} を起動できません"))?;
    let pid = child.id();
    let Ok(output) = tokio::time::timeout(timeout, child.wait_with_output()).await else {
        // An npm install of Claude Code runs under cmd.exe or node.
        if let Some(pid) = pid {
            process::kill_tree(pid);
        }
        bail!("{name} の応答がありません");
    };
    let output = output.with_context(|| format!("{name} を実行できません"))?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        let said = if error.trim().is_empty() {
            text.trim()
        } else {
            error.trim()
        };
        bail!(
            "{}",
            if said.is_empty() {
                output.status.to_string()
            } else {
                said.to_string()
            }
        );
    }
    Ok(text)
}

/// The version in what `command --version` printed.
pub fn reported(command: &str, output: &str) -> anyhow::Result<String> {
    match version::find(output) {
        Some(found) => Ok(found.to_string()),
        None => {
            let said: String = output.trim().chars().take(100).collect();
            bail!("{command} --version の出力を読めません: {said}")
        }
    }
}

/// The `version` of the JSON at `url`; `from` names its server in messages.
pub async fn published(client: &reqwest::Client, url: &str, from: &str) -> anyhow::Result<String> {
    let response = client
        .get(url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .with_context(|| format!("{from}に接続できません"))?;
    if !response.status().is_success() {
        bail!("{from}が {} を返しました", response.status().as_u16());
    }
    let body = response.bytes().await.context("応答を受け取れません")?;
    serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|listed| listed["version"].as_str().map(str::to_string))
        .filter(|found| version::is_version(found))
        .context("応答の形式が違います")
}

/// The newest version of `package` published to npm.
pub async fn npm_latest(
    client: &reqwest::Client,
    registry: &str,
    package: &str,
) -> anyhow::Result<String> {
    let url = format!(
        "{}/{}/latest",
        registry.trim_end_matches('/'),
        package.replace('/', "%2F")
    );
    published(client, &url, "npm ").await
}
