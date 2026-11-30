//! Opening the app window and links (the old server/system.js). Programs get argument arrays,
//! never a shell string.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ad_config::settings::{SETTINGS_FILE, Settings, Theme, settings_from_json};
use anyhow::Context as _;

/// Windows gives a new program every inheritable handle of its parent, even when it is
/// given other stdio. The pipes this process was started with are inheritable, so the app
/// window (or an MCP server) would keep them open after this process ends. A child told to
/// inherit stdio still gets it: std hands it a copy of its own. Call before starting any
/// program.
pub fn keep_std_handles_private() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{
            HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        };
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: takes no pointers.
            let handle = unsafe { GetStdHandle(which) };
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                // SAFETY: only a flag of this process's own handle changes. A handle that
                // refuses stays as it was.
                unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
            }
        }
    }
}

/// Starts a program that outlives this process.
pub(crate) fn detached(
    program: impl AsRef<std::ffi::OsStr>,
    args: &[impl AsRef<std::ffi::OsStr>],
) -> std::io::Result<()> {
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
        detached("rundll32.exe", &["url.dll,FileProtocolHandler", url])
    } else {
        detached(
            if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            },
            &[url],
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

/// The app window's browser profile, in the data folder. Its name decides the window's
/// AppUserModelID ([`app_user_model_id`]), which the taskbar groups windows and pinned
/// shortcuts by. The old app's profile folder is `browser-profile`, as this app's was at first,
/// so both apps' windows grouped together; this one has a name of its own.
pub const PROFILE_FOLDER: &str = "agent-planet";
/// Where this app kept the profile before (sign-ins and the page's own storage are in it),
/// newest first.
const OLD_PROFILE_FOLDERS: [&str; 2] = ["agent-desk-pi", "browser-profile"];

/// The profile to open the window with. An earlier profile folder is moved to the new name
/// once. While a window still has it open it cannot be moved, and is used as it is: a new,
/// empty profile would lose what the user signed in to.
pub fn app_profile(home: &Path) -> PathBuf {
    let new = home.join(PROFILE_FOLDER);
    let old = OLD_PROFILE_FOLDERS
        .into_iter()
        .find(|name| home.join(name).is_dir());
    let Some(name) = old.filter(|_| !new.exists()) else {
        return new;
    };
    let old = home.join(name);
    match std::fs::rename(&old, &new) {
        Ok(()) => new,
        Err(error) => {
            tracing::warn!("cannot move {} to {PROFILE_FOLDER}: {error}", old.display());
            old
        }
    }
}

/// The AppUserModelID Edge gives an `--app` window of `url_app_name` (host + "_" + path, without
/// the port) with this profile folder: Chromium's ShellUtil::BuildAppUserModelId over
/// ("MSEdge", app name, profile id), where the profile id is the folder's name and the profile's
/// ("Default") without anything but letters, digits and dots, and each part longer than 20
/// characters keeps its first 10 and last 10. scripts/install-shortcut.ps1 gives the shortcut
/// this value.
pub fn app_user_model_id(url_app_name: &str, profile_folder: &str) -> String {
    const MAX: usize = 64;
    let profile: String = format!("{profile_folder}.Default")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.')
        .collect();
    let parts = ["MSEdge", url_app_name, profile.as_str()];
    let longest = (MAX - (parts.len() - 1)) / parts.len();
    let shortened: Vec<String> = parts
        .iter()
        .map(|part| {
            let chars: Vec<char> = part.chars().collect();
            if chars.len() <= longest {
                return part.to_string();
            }
            let head: String = chars[..longest / 2].iter().collect();
            let tail: String = chars[chars.len() - longest.div_ceil(2)..].iter().collect();
            head + &tail
        })
        .collect();
    shortened.join(".").replace(' ', "_")
}

/// Whether the app window's title bar should be dark. Edge draws that bar and the page cannot
/// colour it; the one switch, `--force-dark-mode`, also makes the page see a dark system. So it
/// is only for the theme "dark": with "system" the page would stop following Windows. The file is
/// only read here ([`ad_config::settings::SettingsStore::open`] may move a damaged one aside).
pub fn dark_window(home: &Path) -> bool {
    let saved = std::fs::read(home.join(SETTINGS_FILE))
        .ok()
        .and_then(|bytes| {
            let json = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
            serde_json::from_slice(json).ok()
        })
        .unwrap_or_default();
    settings_from_json(saved, &Settings::default()).0.theme == Theme::Dark
}

fn app_window_args(url: &str, profile: &Path, dark: bool) -> Vec<String> {
    let mut args = vec![
        format!("--app={url}"),
        format!("--user-data-dir={}", profile.display()),
        "--window-size=1320,880".into(),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
    ];
    if dark {
        args.push("--force-dark-mode".into());
    }
    args
}

/// Opens the UI as a window of its own (`--app`, with its own browser profile), else in the
/// default browser. A failure is only logged: the address is printed too.
/// `dark` ([`dark_window`]) takes effect only when this starts the profile's browser: while a
/// window of it is open, a new one looks like that one.
pub fn open_app_window(url: &str, profile: &Path, dark: bool) {
    let opened = match find_chromium() {
        Some(browser) => {
            detached(browser, &app_window_args(url, profile, dark)).map_err(anyhow::Error::from)
        }
        None => open_external(url),
    };
    if let Err(error) = opened {
        tracing::warn!("cannot open the app window: {error:#}");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_window_is_grouped_apart_from_the_old_app_s() {
        // What Edge gives the old app's window (and this app's first one): seen on the taskbar.
        assert_eq!(
            super::app_user_model_id("127.0.0.1_/", "browser-profile"),
            "MSEdge.127.0.0.1_/.browserprole.Default"
        );
        let id = super::app_user_model_id("127.0.0.1_/", super::PROFILE_FOLDER);
        assert_eq!(id, "MSEdge.127.0.0.1_/.agentplanet.Default");
        // The shortcut must carry the same value.
        let script = include_str!("../../../scripts/install-shortcut.ps1");
        assert!(script.contains(&format!("'{id}'")), "install-shortcut.ps1");
    }

    #[test]
    fn the_earlier_profile_is_moved_with_what_is_in_it() {
        let home = std::env::temp_dir().join(format!("ad-profile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let old = home.join("browser-profile").join("Default");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("Cookies"), "signed in").unwrap();
        let profile = super::app_profile(&home);
        assert_eq!(profile, home.join(super::PROFILE_FOLDER));
        let moved = profile.join("Default").join("Cookies");
        assert_eq!(std::fs::read_to_string(moved).unwrap(), "signed in");
        assert!(!home.join("browser-profile").exists());
        // Once there, a new one stays and nothing else is moved.
        std::fs::create_dir_all(home.join("browser-profile")).unwrap();
        assert_eq!(super::app_profile(&home), profile);
        assert!(home.join("browser-profile").exists());
        std::fs::remove_dir_all(&home).unwrap();
        // A first start makes the new one.
        assert_eq!(super::app_profile(&home), home.join(super::PROFILE_FOLDER));
    }

    /// As the server starts a window that stays open: the pipes it was started with must end
    /// with it, or whoever reads them waits as long as the window does.
    #[cfg(windows)]
    #[test]
    fn a_program_that_stays_does_not_hold_the_pipes_of_the_server() {
        use std::io::Read as _;
        use std::process::{Command, Stdio};
        const ROLE: &str = "AD_TEST_AS_THE_SERVER";
        if std::env::var_os(ROLE).is_some() {
            super::keep_std_handles_private();
            // About five seconds.
            super::detached("ping.exe", &["-n", "6", "127.0.0.1"]).unwrap();
            return;
        }
        let name = "browser::tests::a_program_that_stays_does_not_hold_the_pipes_of_the_server";
        let started = std::time::Instant::now();
        let mut server = Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact"])
            .env(ROLE, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = String::new();
        server
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut said)
            .unwrap();
        let waited = started.elapsed();
        assert!(server.wait().unwrap().success(), "{said}");
        assert!(said.contains("1 passed"), "{said}");
        assert!(waited.as_secs() < 4, "the pipe stayed open for {waited:?}");
    }

    #[test]
    fn the_title_bar_is_dark_only_with_the_dark_theme() {
        let home = std::env::temp_dir().join(format!("ad-window-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        // The default theme is dark.
        assert!(super::dark_window(&home));
        let file = home.join("settings.json");
        for (theme, dark) in [("dark", true), ("light", false), ("system", false)] {
            std::fs::write(&file, format!(r#"{{"theme":"{theme}"}}"#)).unwrap();
            assert_eq!(super::dark_window(&home), dark, "{theme}");
            let args = super::app_window_args("http://127.0.0.1:1/", &home, dark);
            assert_eq!(args.iter().any(|a| a == "--force-dark-mode"), dark);
        }
        // A damaged file is left where it is.
        std::fs::write(&file, "{").unwrap();
        assert!(super::dark_window(&home));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{");
        std::fs::remove_dir_all(&home).unwrap();
    }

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
