//! Which folders a workspace-write command may change.

use std::path::{Path, PathBuf};

/// Resolves links and `..`, without the `\\?\` prefix Windows adds (cmd.exe
/// and many tools cannot use it as a working directory).
pub(crate) fn canonical_dir(path: &Path) -> anyhow::Result<PathBuf> {
    let resolved = std::fs::canonicalize(path)
        .map_err(|error| anyhow::anyhow!("フォルダを開けません: {}: {error}", path.display()))?;
    anyhow::ensure!(
        resolved.is_dir(),
        "フォルダではありません: {}",
        path.display()
    );
    Ok(without_verbatim_prefix(resolved))
}

fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text
        .strip_prefix(r"\\?\")
        .filter(|rest| rest.get(1..2) == Some(":"))
    {
        PathBuf::from(rest)
    } else {
        path
    }
}

/// Folders that must not become writable. Making them writable would let a
/// "restricted" command change most of the account or system, and on Windows
/// would also rewrite the permissions of everything below them.
pub(crate) struct Protected {
    /// A root may not be one of these or contain one.
    containers: Vec<PathBuf>,
    /// A root may not be inside one of these.
    trees: Vec<PathBuf>,
}

impl Protected {
    pub(crate) fn from_environment() -> Self {
        let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
        let (containers, trees): (Vec<_>, Vec<_>) = if cfg!(windows) {
            let trees: Vec<PathBuf> = ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)"]
                .into_iter()
                .filter_map(var)
                .collect();
            let containers = ["USERPROFILE", "APPDATA", "LOCALAPPDATA", "ProgramData"]
                .into_iter()
                .filter_map(var)
                .chain(trees.clone())
                .collect();
            (containers, trees)
        } else {
            let trees: Vec<PathBuf> = [
                "/etc", "/usr", "/bin", "/sbin", "/lib", "/boot", "/dev", "/proc", "/sys",
                "/System",
            ]
            .into_iter()
            .map(PathBuf::from)
            .collect();
            (
                var("HOME").into_iter().chain(trees.clone()).collect(),
                trees,
            )
        };
        Self::new(containers, trees)
    }

    fn new(containers: Vec<PathBuf>, trees: Vec<PathBuf>) -> Self {
        let resolve = |paths: Vec<PathBuf>| {
            paths
                .into_iter()
                .filter(|path| !path.as_os_str().is_empty())
                .map(|path| canonical_dir(&path).unwrap_or(path))
                .collect()
        };
        Self {
            containers: resolve(containers),
            trees: resolve(trees),
        }
    }

    /// No writable root may be `path` or contain it.
    pub(crate) fn keep_outside(&mut self, path: &Path) {
        self.containers.push(path.to_path_buf());
    }

    pub(crate) fn check(&self, root: &Path) -> anyhow::Result<()> {
        let too_broad = root.parent().is_none()
            || self.containers.iter().any(|path| contains(root, path))
            || self.trees.iter().any(|path| contains(path, root));
        anyhow::ensure!(
            !too_broad,
            "このフォルダは範囲が広すぎるか、システムのフォルダなので、書き込み可能にできません: {}。プロジェクトのフォルダを指定してください",
            root.display()
        );
        Ok(())
    }
}

/// A path as compared on this platform: Windows paths ignore case.
pub(crate) fn comparison_key(path: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().replace('/', r"\").to_lowercase())
    } else {
        path.to_path_buf()
    }
}

/// True when `inner` is `outer` or below it.
fn contains(outer: &Path, inner: &Path) -> bool {
    comparison_key(inner).starts_with(comparison_key(outer))
}

/// The canonical writable roots: the working directory first, then the extra
/// roots, without duplicates.
pub(crate) fn writable_roots(
    cwd: &Path,
    extra: &[PathBuf],
    protected: &Protected,
) -> anyhow::Result<Vec<PathBuf>> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for path in std::iter::once(cwd).chain(extra.iter().map(PathBuf::as_path)) {
        let root = canonical_dir(path)?;
        protected.check(&root)?;
        if !roots
            .iter()
            .any(|seen| comparison_key(seen) == comparison_key(&root))
        {
            roots.push(root);
        }
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn broad_and_system_folders_are_refused() {
        let protected = Protected::from_environment();
        let profile = PathBuf::from(std::env::var("USERPROFILE").unwrap());
        let system_root = std::env::var("SystemRoot").unwrap();
        for bad in [
            PathBuf::from(r"C:\"),
            PathBuf::from(r"F:\"),
            profile.clone(),
            profile.parent().unwrap().to_path_buf(),
            PathBuf::from(&system_root),
            PathBuf::from(format!(r"{}\System32", system_root.to_uppercase())),
            PathBuf::from(std::env::var("LOCALAPPDATA").unwrap()),
        ] {
            assert!(protected.check(&bad).is_err(), "{} accepted", bad.display());
        }
        for good in [
            profile.join("projects").join("app"),
            PathBuf::from(r"F:\projects\app"),
        ] {
            protected.check(&good).unwrap();
        }
    }

    #[test]
    fn roots_are_canonical_and_unique() {
        let base = std::env::temp_dir().join(format!("ad-sandbox-roots-{}", std::process::id()));
        std::fs::create_dir_all(base.join("a/b")).unwrap();
        let protected = Protected::new(Vec::new(), Vec::new());
        let roots = writable_roots(
            &base.join("a"),
            &[base.join("a/b/.."), base.join("a/b")],
            &protected,
        )
        .unwrap();
        assert_eq!(roots.len(), 2);
        assert!(!roots[0].to_string_lossy().starts_with(r"\\?\"));
        assert!(writable_roots(&base.join("missing"), &[], &protected).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
