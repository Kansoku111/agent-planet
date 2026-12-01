//! The user's Antigravity CLI: its version, the newest one published, and `agy update`.
//!
//! `agy update` has no form that only checks, so the newest version is read from the release
//! manifest the official installer (antigravity.google/cli/install.ps1) reads: a public file,
//! asked for without a sign-in. agy also updates itself in the background.

use std::time::Duration;

use anyhow::anyhow;

use super::cli;
use crate::claude::ClaudeOptions;

/// Where the release manifests are.
pub const AGY_MANIFESTS: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app";

/// Runs the installed agy with `args`; its output, or None when it is not installed.
async fn run(
    options: &ClaudeOptions,
    args: &[&str],
    timeout: Duration,
) -> anyhow::Result<Option<String>> {
    let env = (options.environment)();
    let Some(agy) = (options.find_agy)(&env) else {
        return Ok(None);
    };
    cli::run("agy", &agy, env, args, timeout).await.map(Some)
}

pub async fn installed(options: &ClaudeOptions) -> anyhow::Result<Option<String>> {
    run(options, &["--version"], cli::VERSION_TIMEOUT)
        .await?
        .map(|output| cli::reported("agy", &output))
        .transpose()
}

fn last_line(text: &str) -> &str {
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
}

/// `agy update`; false when agy is not installed.
pub async fn update(options: &ClaudeOptions) -> anyhow::Result<bool> {
    // agy 1.5.21 prints its progress and internal logs first: what happened comes last.
    let output = run(options, &["update"], cli::UPDATE_TIMEOUT)
        .await
        .map_err(|error| anyhow!("{}", last_line(&format!("{error:#}"))))?;
    if let Some(output) = &output {
        tracing::info!("agy update: {}", last_line(output));
    }
    Ok(output.is_some())
}

/// The manifest of this PC's build, named as the installer names it.
fn manifest() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{os}_{arch}.json")
}

pub async fn latest(client: &reqwest::Client, manifests: &str) -> anyhow::Result<String> {
    let url = format!(
        "{}/manifests/{}",
        manifests.trim_end_matches('/'),
        manifest()
    );
    cli::published(client, &url, "Antigravity の配布元").await
}
