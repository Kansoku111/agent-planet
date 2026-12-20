use super::*;
use std::{fs, path::PathBuf};

pub struct Files<'a> {
    pub cwd: &'a Path,
    pub mode: PermissionMode,
}
impl Files<'_> {
    pub fn path(&self, s: &str, writing: bool) -> Result<PathBuf> {
        ensure!(
            !s.is_empty() && (!writing || self.mode != PermissionMode::ReadOnly),
            "File access denied"
        );
        let path = self.cwd.join(s);
        let target = if writing && !path.try_exists()? {
            path.parent()
                .context("Missing folder")?
                .canonicalize()?
                .join(path.file_name().context("Missing name")?)
        } else {
            path.canonicalize()?
        };
        ensure!(
            self.mode == PermissionMode::FullAccess || target.starts_with(self.cwd.canonicalize()?),
            "Path outside workspace"
        );
        Ok(target)
    }
    pub fn save(&self, s: &str, data: &[u8]) -> Result<ToolOutput> {
        let file = self.path(s, true)?;
        ad_core::fs::write_atomic(&file, data, ad_core::fs::FileAccess::OwnerOnly)?;
        Ok(text(format!("Saved to {s}")))
    }
    pub fn export(&self, a: &Value, s: String) -> Result<ToolOutput> {
        if let Some(path) = a["filePath"].as_str() {
            self.save(path, s.as_bytes())
        } else {
            Ok(text(s))
        }
    }
    pub fn upload(&self, a: &Value) -> Result<Vec<String>> {
        a["filePaths"]
            .as_array()
            .context("Missing filePaths")?
            .iter()
            .map(|v| {
                let p = self.path(v.as_str().context("File name")?, false)?;
                ensure!(fs::metadata(&p)?.is_file(), "Not a regular file");
                Ok(p.to_string_lossy().into_owned())
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_and_writes_are_confined() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        fs::create_dir(&root).unwrap();
        fs::write(dir.path().join("outside"), "test").unwrap();
        let mut files = Files {
            cwd: &root,
            mode: PermissionMode::WorkspaceWrite,
        };
        files.save("ok", b"ok").unwrap();
        assert!(files.path("../outside", false).is_err());
        assert!(files.path("../new", true).is_err());
        #[cfg(windows)]
        let link = std::os::windows::fs::symlink_dir(dir.path(), root.join("link"));
        #[cfg(unix)]
        let link = std::os::unix::fs::symlink(dir.path(), root.join("link"));
        if link.is_ok() {
            assert!(files.path("link/outside", false).is_err());
            assert!(files.path("link/new", true).is_err());
        }
        files.mode = PermissionMode::ReadOnly;
        assert!(files.path("ok", false).is_ok());
        assert!(files.save("ok", b"bad").is_err());
    }
}
