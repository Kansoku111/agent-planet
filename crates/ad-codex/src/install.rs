//! Finding the Codex CLI: the version-pinned `@openai/codex` npm package of this app, never a
//! `codex` from PATH (it may be any version, with the user's own configuration). A path set by
//! the user replaces it.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};

/// The version in package.json. The protocol types this crate builds on (schema/) come from it.
pub const CODEX_VERSION: &str = "0.177.4";

#[derive(Debug)]
pub(crate) struct VersionMismatch;

impl std::fmt::Display for VersionMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "同梱の Codex の版が一致しません（{CODEX_VERSION} が必要）。Agent Planet を再起動してください。ソース版は「ビルドして再起動」を選んでください。"
        )
    }
}

impl std::error::Error for VersionMismatch {}

/// A program to start as the app-server.
#[derive(Clone, Debug, PartialEq)]
pub struct Program {
    pub path: PathBuf,
    /// Arguments before Agent Planet's own (a test's script).
    pub args: Vec<String>,
}

impl Program {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Program {
            path: path.into(),
            args: Vec::new(),
        }
    }
}

/// `(npm platform package, target triple)` of this build.
fn platform() -> anyhow::Result<(&'static str, &'static str)> {
    Ok(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => ("codex-win32-x64", "x86_64-pc-windows-msvc"),
        ("windows", "aarch64") => ("codex-win32-arm64", "aarch64-pc-windows-msvc"),
        ("linux", "x86_64") => ("codex-linux-x64", "x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => ("codex-linux-arm64", "aarch64-unknown-linux-musl"),
        ("macos", "x86_64") => ("codex-darwin-x64", "x86_64-apple-darwin"),
        ("macos", "aarch64") => ("codex-darwin-arm64", "aarch64-apple-darwin"),
        _ => bail!("Bundled Codex does not support this platform"),
    })
}

/// The folders whose `node_modules` may hold the package: beside the executable's parent
/// folders (an installed app, or `target/` inside the source tree), else the source tree this
/// was built from.
pub fn default_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = std::env::current_exe()
        .ok()
        .iter()
        .flat_map(|exe| exe.ancestors().skip(1))
        .map(Path::to_path_buf)
        .collect();
    roots.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    roots
}

/// The executable of the bundled package in the first of `roots` that has it installed.
pub fn bundled_codex(roots: &[PathBuf]) -> anyhow::Result<PathBuf> {
    let (package, triple) = platform()?;
    let modules = roots
        .iter()
        .map(|root| root.join("node_modules").join("@openai"))
        .find(|modules| modules.join("codex").join("package.json").is_file())
        .context(
            "同梱の Codex が見つかりません。Agent Planet のフォルダで `npm install` を実行してください。",
        )?;
    let manifest = modules.join("codex").join("package.json");
    let version = std::fs::read(&manifest)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|manifest| manifest["version"].as_str().map(str::to_string))
        .with_context(|| format!("cannot read {}", manifest.display()))?;
    if version != CODEX_VERSION {
        bail!(VersionMismatch);
    }
    let executable = if cfg!(windows) { "codex.exe" } else { "codex" };
    // npm puts the platform package beside the launcher, or inside it.
    [
        modules.join(package),
        modules
            .join("codex")
            .join("node_modules")
            .join("@openai")
            .join(package),
    ]
    .into_iter()
    .map(|root| {
        root.join("vendor")
            .join(triple)
            .join("bin")
            .join(executable)
    })
    .find(|path| path.is_file())
    .with_context(|| format!("同梱の Codex の実行ファイルがありません（@openai/{package}）"))
}

/// The program to run: `replacement` (the user's setting) when set, else the bundled one.
pub fn resolve(replacement: Option<&str>, roots: &[PathBuf]) -> anyhow::Result<Program> {
    match replacement.map(str::trim).filter(|path| !path.is_empty()) {
        Some(path) => {
            let path = PathBuf::from(path);
            // A relative path would depend on the working folder; a bare name would search PATH.
            if !path.is_absolute() || !path.is_file() {
                bail!(
                    "指定された Codex の実行ファイルが見つかりません（絶対パスで指定してください）"
                );
            }
            Ok(Program::new(path))
        }
        None => Ok(Program::new(bundled_codex(roots)?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ad-codex-install-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn install(root: &Path, version: &str) -> PathBuf {
        let (package, triple) = platform().unwrap();
        let modules = root.join("node_modules/@openai");
        std::fs::create_dir_all(modules.join("codex")).unwrap();
        std::fs::write(
            modules.join("codex/package.json"),
            format!(r#"{{"name":"@openai/codex","version":"{version}"}}"#),
        )
        .unwrap();
        let bin = modules
            .join(package)
            .join("vendor")
            .join(triple)
            .join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
        std::fs::write(&exe, "").unwrap();
        exe
    }

    #[test]
    fn only_the_pinned_version_is_used_and_a_setting_replaces_it() {
        let root = folder("pinned");
        let missing = bundled_codex(std::slice::from_ref(&root)).unwrap_err();
        assert!(missing.to_string().contains("npm install"), "{missing}");

        let exe = install(&root, CODEX_VERSION);
        let found = bundled_codex(std::slice::from_ref(&root)).unwrap();
        assert_eq!(found.canonicalize().unwrap(), exe.canonicalize().unwrap());
        assert_eq!(
            resolve(None, std::slice::from_ref(&root)).unwrap().path,
            found
        );
        assert_eq!(
            resolve(Some("  "), std::slice::from_ref(&root))
                .unwrap()
                .path,
            found
        );

        install(&root, "0.1.0");
        let other = bundled_codex(std::slice::from_ref(&root)).unwrap_err();
        assert!(other.to_string().contains(CODEX_VERSION), "{other}");
        let usage = crate::limits::Tracker::default().read(Err(other), 0);
        assert_eq!(usage["status"], "error");
        assert!(
            usage["message"].as_str().unwrap().contains("再起動"),
            "{usage}"
        );

        let mine = root.join("my-codex.exe");
        std::fs::write(&mine, "").unwrap();
        assert_eq!(
            resolve(mine.to_str(), std::slice::from_ref(&root))
                .unwrap()
                .path,
            mine
        );
        assert!(resolve(Some("codex"), &[]).is_err());
        assert!(resolve(root.join("gone.exe").to_str(), &[]).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
