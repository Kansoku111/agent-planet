//! Opening the app window and links (the old server/system.js). Programs get argument arrays,
//! never a shell string.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Context as _;

/// Starts a program that outlives this process.
fn detached(program: impl AsRef<std::ffi::OsStr>, args: &[String]) -> std::io::Result<()> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    command.spawn().map(drop)
}

fn is_web_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Opens an http(s) URL in the user's default browser; anything else is ignored.
pub fn open_external(url: &str) -> anyhow::Result<()> {
    if !is_web_url(url) {
        return Ok(());
    }
    let result = if cfg!(windows) {
        // rundll32 avoids cmd.exe parsing of `&` in OAuth URLs.
        detached(
            "rundll32.exe",
            &["url.dll,FileProtocolHandler".into(), url.into()],
        )
    } else {
        detached(
            if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            },
            &[url.into()],
        )
    };
    result.context("ブラウザを開けませんでした")
}

/// An installed Chromium browser; Edge first, as it is always there on Windows.
fn find_chromium() -> Option<PathBuf> {
    let candidates: Vec<PathBuf> = if cfg!(windows) {
        [
            (
                "ProgramFiles(x86)",
                r"Microsoft\Edge\Application\msedge.exe",
            ),
            ("ProgramFiles", r"Microsoft\Edge\Application\msedge.exe"),
            ("ProgramFiles", r"Google\Chrome\Application\chrome.exe"),
            ("LOCALAPPDATA", r"Google\Chrome\Application\chrome.exe"),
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

/// Opens the UI as a window of its own (`--app`, with its own browser profile), else in the
/// default browser. A failure is only logged: the address is printed too.
pub fn open_app_window(url: &str, profile: &Path) {
    let opened = match find_chromium() {
        Some(browser) => detached(
            browser,
            &[
                format!("--app={url}"),
                format!("--user-data-dir={}", profile.display()),
                "--window-size=1320,880".into(),
                "--no-first-run".into(),
                "--no-default-browser-check".into(),
            ],
        )
        .map_err(anyhow::Error::from),
        None => open_external(url),
    };
    if let Err(error) = opened {
        tracing::warn!("cannot open the app window: {error:#}");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_web_links_are_opened() {
        assert!(super::is_web_url("https://example.com/?a=1&b=2"));
        assert!(super::is_web_url("HTTP://127.0.0.1:1/"));
        for url in [
            "file:///C:/Windows/System32/calc.exe",
            "C:\\x.exe",
            "javascript:alert(1)",
            "ms-settings:",
        ] {
            assert!(!super::is_web_url(url), "{url}");
        }
    }
}
