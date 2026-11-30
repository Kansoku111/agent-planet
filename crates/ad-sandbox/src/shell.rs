//! Which shell runs a command line.
//!
//! Windows follows the old app: PowerShell, found in the PowerShell 7 install
//! folder, then PATH (including the Microsoft Store alias), then Windows
//! PowerShell 5.1. Git Bash is used only when asked for. Other platforms use
//! bash.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShellKind {
    /// PowerShell 7 or Windows PowerShell 5.1.
    PowerShell,
    GitBash,
    /// The system bash (or sh) on Linux and macOS.
    Bash,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ShellInfo {
    pub kind: ShellKind,
    pub path: PathBuf,
    /// True for Windows PowerShell 5.1, which lacks `&&`, `||` and other
    /// PowerShell 7 syntax. Tool descriptions should say so.
    pub windows_powershell: bool,
}

impl ShellInfo {
    pub fn platform_default() -> ShellKind {
        if cfg!(windows) {
            ShellKind::PowerShell
        } else {
            ShellKind::Bash
        }
    }

    /// The program and arguments that run `command`.
    pub(crate) fn argv(&self, command: &str) -> Vec<String> {
        let program = self.path.to_string_lossy().into_owned();
        match self.kind {
            ShellKind::PowerShell => {
                // Output is decoded as UTF-8, but Windows PowerShell writes the
                // OEM code page by default. Setting the console encoding also
                // makes native programs in the same console emit UTF-8. Kept on
                // one line so PowerShell's error line numbers stay right.
                const PREAMBLE: &str = "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); $OutputEncoding = [System.Text.UTF8Encoding]::new($false); ";
                // Without this, 5.1 writes progress records to stderr as CLIXML.
                const QUIET: &str = "$ProgressPreference = 'SilentlyContinue'; ";
                let quiet = if self.windows_powershell { QUIET } else { "" };
                vec![
                    program,
                    "-NoLogo".into(),
                    "-NoProfile".into(),
                    "-NonInteractive".into(),
                    "-Command".into(),
                    format!("{quiet}{PREAMBLE}{command}"),
                ]
            }
            ShellKind::GitBash => vec![
                program,
                "--noprofile".into(),
                "--norc".into(),
                "-c".into(),
                command.into(),
            ],
            ShellKind::Bash => vec![program, "-c".into(), command.into()],
        }
    }
}

/// Finds the shell of the given kind.
///
/// `restricted` is true when the command will run under a restricted token:
/// Microsoft Store apps cannot be started that way (CreateProcessAsUserW fails
/// with "access denied"), so Store aliases are skipped.
pub(crate) fn resolve(
    kind: ShellKind,
    restricted: bool,
    configured: Option<&Path>,
    var: &dyn Fn(&str) -> Option<String>,
    exists: &dyn Fn(&Path) -> bool,
) -> anyhow::Result<ShellInfo> {
    if let Some(path) = configured {
        anyhow::ensure!(
            exists(path),
            "指定されたシェルが見つかりません: {}",
            path.display()
        );
        return Ok(ShellInfo {
            kind,
            path: path.to_path_buf(),
            windows_powershell: is_windows_powershell(path),
        });
    }
    let candidates = match kind {
        ShellKind::PowerShell => powershell_candidates(var),
        ShellKind::GitBash => git_bash_candidates(var),
        ShellKind::Bash => vec![
            PathBuf::from("/bin/bash"),
            PathBuf::from("/usr/bin/bash"),
            PathBuf::from("/bin/sh"),
        ],
    };
    let found = candidates
        .into_iter()
        .filter(|path| !(restricted && is_store_app_path(path)))
        .find(|path| exists(path));
    match found {
        Some(path) => {
            let windows_powershell = kind == ShellKind::PowerShell && is_windows_powershell(&path);
            Ok(ShellInfo {
                kind,
                path,
                windows_powershell,
            })
        }
        None => anyhow::bail!(match kind {
            ShellKind::PowerShell => "PowerShell が見つかりません",
            ShellKind::GitBash =>
                "Git Bash が見つかりません。Git for Windows をインストールするか、シェルのパスを指定してください",
            ShellKind::Bash => "bash も sh も見つかりません",
        }),
    }
}

fn is_windows_powershell(path: &Path) -> bool {
    // Splitting on both separators keeps this testable on every platform.
    let text = path.to_string_lossy();
    text.rsplit(['\\', '/'])
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case("powershell.exe"))
}

fn is_store_app_path(path: &Path) -> bool {
    path.to_string_lossy()
        .split(['\\', '/'])
        .any(|part| part.eq_ignore_ascii_case("WindowsApps"))
}

fn path_entries(var: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    var("PATH")
        .unwrap_or_default()
        .split(';')
        .map(|entry| entry.trim().trim_matches('"').to_string())
        // A relative PATH entry would let a file in the workspace pose as the shell.
        .filter(|entry| Path::new(entry).is_absolute() || entry.get(1..3) == Some(":\\"))
        .map(PathBuf::from)
        .collect()
}

fn powershell_candidates(var: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let program_files = var("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    let system_root = var("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let mut candidates = vec![PathBuf::from(format!(
        r"{program_files}\PowerShell\7\pwsh.exe"
    ))];
    candidates.extend(
        path_entries(var)
            .into_iter()
            .map(|dir| dir.join("pwsh.exe")),
    );
    candidates.push(PathBuf::from(format!(
        r"{system_root}\System32\WindowsPowerShell\v1.0\powershell.exe"
    )));
    candidates
}

/// Only Git for Windows locations. A bare `bash.exe` from PATH is not used:
/// on Windows it is often the WSL launcher, which runs in another system.
fn git_bash_candidates(var: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for (name, suffix) in [
        ("ProgramFiles", r"\Git\bin\bash.exe"),
        ("ProgramFiles(x86)", r"\Git\bin\bash.exe"),
        ("LOCALAPPDATA", r"\Programs\Git\bin\bash.exe"),
    ] {
        if let Some(base) = var(name) {
            candidates.push(PathBuf::from(format!("{base}{suffix}")));
        }
    }
    // Other install folders: derive them from the PATH entry that holds git.exe.
    for dir in path_entries(var) {
        let text = dir.to_string_lossy().into_owned();
        let lower = text.trim_end_matches('\\').to_ascii_lowercase();
        for tail in [
            r"\cmd",
            r"\mingw64\bin",
            r"\ucrt64\bin",
            r"\clangarm64\bin",
            r"\bin",
        ] {
            if lower
                .strip_suffix(tail)
                .is_some_and(|root| root.ends_with(r"\git"))
            {
                let root = &text[..lower.len() - tail.len()];
                candidates.push(PathBuf::from(format!(r"{root}\bin\bash.exe")));
            }
        }
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.to_string())
        }
    }

    const STORE: &str = r"C:\Users\u\AppData\Local\Microsoft\WindowsApps";

    fn exists_in<'a>(files: &'a [&'a str]) -> impl Fn(&Path) -> bool + 'a {
        move |path| {
            let path = path
                .to_string_lossy()
                .replace('/', r"\")
                .to_ascii_lowercase();
            files.iter().any(|file| file.to_ascii_lowercase() == path)
        }
    }

    #[test]
    fn store_pwsh_is_used_unrestricted_but_skipped_when_restricted() {
        let vars = [
            ("PATH", STORE),
            ("SystemRoot", r"C:\Windows"),
            ("ProgramFiles", r"C:\Program Files"),
        ];
        let store_pwsh = format!(r"{STORE}\pwsh.exe");
        let winps = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
        let files = [store_pwsh.as_str(), winps];
        let open = resolve(
            ShellKind::PowerShell,
            false,
            None,
            &env(&vars),
            &exists_in(&files),
        )
        .unwrap();
        assert!(!open.windows_powershell);
        let boxed = resolve(
            ShellKind::PowerShell,
            true,
            None,
            &env(&vars),
            &exists_in(&files),
        )
        .unwrap();
        assert!(boxed.windows_powershell);
        assert_eq!(boxed.path, PathBuf::from(winps));
    }

    #[test]
    fn installed_pwsh_wins_over_path() {
        let vars = [("PATH", STORE), ("ProgramFiles", r"C:\Program Files")];
        let msi = r"C:\Program Files\PowerShell\7\pwsh.exe";
        let store_pwsh = format!(r"{STORE}\pwsh.exe");
        let files = [msi, store_pwsh.as_str()];
        let shell = resolve(
            ShellKind::PowerShell,
            true,
            None,
            &env(&vars),
            &exists_in(&files),
        )
        .unwrap();
        assert_eq!(shell.path, PathBuf::from(msi));
    }

    #[test]
    fn git_bash_never_comes_from_a_bare_path_entry() {
        let vars = [("PATH", r"C:\Windows\System32")];
        let wsl = r"C:\Windows\System32\bash.exe";
        assert!(
            resolve(
                ShellKind::GitBash,
                false,
                None,
                &env(&vars),
                &exists_in(&[wsl])
            )
            .is_err()
        );
    }

    #[test]
    fn git_bash_is_found_from_git_on_path() {
        for entry in [r"D:\Tools\Git\cmd", r"D:\Tools\Git\ucrt64\bin"] {
            let vars = [("PATH", entry)];
            let bash = r"D:\Tools\Git\bin\bash.exe";
            let shell = resolve(
                ShellKind::GitBash,
                false,
                None,
                &env(&vars),
                &exists_in(&[bash]),
            )
            .unwrap();
            assert_eq!(shell.path, PathBuf::from(bash));
        }
    }

    #[test]
    fn relative_path_entries_are_ignored() {
        let vars = [("PATH", r"tools;.")];
        let files = [r"tools\pwsh.exe", r".\pwsh.exe"];
        assert!(
            resolve(
                ShellKind::PowerShell,
                false,
                None,
                &env(&vars),
                &exists_in(&files)
            )
            .is_err()
        );
    }
}
