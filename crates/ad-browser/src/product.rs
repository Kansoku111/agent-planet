use anyhow::{bail, ensure};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Product {
    pub program: PathBuf,
    pub kind: String,
}

pub fn override_path() -> Option<PathBuf> {
    std::env::var_os("AGENT_PLANET_CHROME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn installed(kind: &str) -> Option<PathBuf> {
    let files: &[&str] = match kind {
        "brave" => &[
            "BraveSoftware/Brave-Browser/Application/brave.exe",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "/usr/bin/brave-browser",
            "/usr/bin/brave",
        ],
        "chrome" => &[
            "Google/Chrome/Application/chrome.exe",
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
        ],
        "edge" => &[
            "Microsoft/Edge/Application/msedge.exe",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/usr/bin/microsoft-edge",
        ],
        _ => return None,
    };
    if cfg!(windows) {
        ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(|base| {
                PathBuf::from(base).join(files[0].replace('/', std::path::MAIN_SEPARATOR_STR))
            })
            .find(|p| p.is_absolute() && p.is_file())
    } else {
        files[1..].iter().map(PathBuf::from).find(|p| p.is_file())
    }
}

pub fn detect(kind: &str) -> anyhow::Result<Product> {
    if let Some(program) = override_path() {
        ensure!(
            program.is_absolute() && program.is_file(),
            "AGENT_PLANET_CHROME の実行ファイルが見つかりません"
        );
        let kind = match program
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase()
            .as_str()
        {
            "brave" | "brave-browser" => "brave".into(),
            "chrome" | "google-chrome" => "chrome".into(),
            "msedge" => "edge".into(),
            _ => {
                use std::hash::{DefaultHasher, Hash, Hasher};
                let mut h = DefaultHasher::new();
                program.hash(&mut h);
                format!("custom-{:x}", h.finish())
            }
        };
        return Ok(Product { program, kind });
    }
    select(kind, installed)
}
fn select(kind: &str, find: impl Fn(&str) -> Option<PathBuf>) -> anyhow::Result<Product> {
    for name in ["chrome", "edge", "brave"] {
        if (matches!(kind, "" | "auto") || kind == name)
            && let Some(program) = find(name)
        {
            return Ok(Product {
                program,
                kind: name.into(),
            });
        }
    }
    bail!("操作ブラウザ（{kind}）が見つかりません。設定 → 一般で選び直してください")
}

impl Product {
    pub fn folder(&self, home: &Path) -> PathBuf {
        let separate = home.join("browser-tools").join(&self.kind);
        let legacy = home.join("chrome-tool-profile");
        // Never switch a product back to the old folder after it has its own login.
        if !separate.join("chrome-tool-profile").exists()
            && legacy.is_dir()
            && self.owns_legacy(home, &legacy)
        {
            home.to_owned()
        } else {
            separate
        }
    }

    fn owns_legacy(&self, home: &Path, profile: &Path) -> bool {
        if let Ok(bytes) = std::fs::read(profile.join("Last Browser")) {
            let utf16 = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| u16::from_le_bytes(*p))
                .collect::<Vec<_>>();
            return String::from_utf16_lossy(&utf16)
                .trim_matches(['\u{feff}', '\0', '\r', '\n'])
                .eq_ignore_ascii_case(&self.program.to_string_lossy());
        }
        let Ok(data) = std::fs::read(home.join("chrome-tool.json")) else {
            return false;
        };
        let Ok(state) = serde_json::from_slice::<serde_json::Value>(&data) else {
            return false;
        };
        if let Some(product) = state.get("product") {
            // Once adopted, a browser update must not strand the old profile.
            return product == &self.kind;
        }
        // Windows automation launches can omit Last Browser. A port is not evidence
        // of ownership. Match the exact build against installed products, not cookies.
        let Ok(version) = std::fs::read_to_string(profile.join("Last Version")) else {
            return false;
        };
        self.matches_build(version.trim(), installed)
    }

    fn matches_build(&self, version: &str, find: impl Fn(&str) -> Option<PathBuf>) -> bool {
        if version.split('.').count() != 4 || !version.split('.').all(|n| n.parse::<u32>().is_ok())
        {
            return false;
        }
        let mut matching = ["chrome", "edge", "brave"].into_iter().filter_map(|kind| {
            let program = find(kind)?;
            let library = if kind == "edge" {
                "msedge.dll"
            } else {
                "chrome.dll"
            };
            program
                .parent()?
                .join(version)
                .join(library)
                .is_file()
                .then_some((kind, program))
        });
        matching
            .next()
            .is_some_and(|(kind, program)| self.kind == kind && self.program == program)
            && matching.next().is_none()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_reuse_an_identified_legacy_profile() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let chrome = Product {
            program: root.join("chrome.exe"),
            kind: "chrome".into(),
        };
        let edge = Product {
            program: root.join("msedge.exe"),
            kind: "edge".into(),
        };
        let dir = root.join("chrome-tool-profile");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(root.join("chrome-tool.json"), r#"{"port":1234}"#).unwrap();
        assert_ne!(chrome.folder(root), root);
        let marker: Vec<u8> = chrome
            .program
            .to_string_lossy()
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        std::fs::write(dir.join("Last Browser"), marker).unwrap();
        assert_eq!(chrome.folder(root), root);
        assert_ne!(edge.folder(root), root);
    }
    #[test]
    fn a_port_only_profile_needs_one_exact_installed_build() {
        let root = tempfile::tempdir().unwrap();
        let product = Product {
            kind: "brave".into(),
            program: root.path().join("brave.exe"),
        };
        let version = "159.1.2.3";
        let build = root.path().join(version);
        std::fs::create_dir(&build).unwrap();
        std::fs::write(build.join("chrome.dll"), []).unwrap();
        let find = |k: &str| (k == "brave").then(|| product.program.clone());
        assert!(product.matches_build(version, find));
        assert!(!product.matches_build("159.1.2.2", find));
        assert!(!product.matches_build(version, |k| Some(root.path().join(format!("{k}.exe")))));
        assert!(!product.matches_build("../159.1.2.3", find));
        std::fs::create_dir(root.path().join("chrome-tool-profile")).unwrap();
        std::fs::write(
            root.path().join("chrome-tool.json"),
            r#"{"product":"brave"}"#,
        )
        .unwrap();
        assert_eq!(product.folder(root.path()), root.path());
    }
    #[test]
    fn explicit_selection_never_falls_back() {
        let find = |n: &str| (n != "brave").then(|| PathBuf::from(n));
        assert_eq!(select("auto", find).unwrap().kind, "chrome");
        assert_eq!(select("edge", find).unwrap().kind, "edge");
        assert!(select("brave", find).is_err());
        assert!(select("../etc", find).is_err());
    }
}
