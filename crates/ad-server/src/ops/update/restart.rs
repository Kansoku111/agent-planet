//! What `app.restart` does before it starts again (the old server/app-restart.js): the UI of a
//! source checkout is rebuilt. The program itself is not (that is `cargo build`'s work).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, bail};

use super::process;

const VITE: &str = "node_modules/vite/bin/vite.js";
const CONFIG: &str = "web/vite.config.ts";
const BUILD_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The source checkout whose build `web_dist` serves; None for an install.
pub fn checkout(web_dist: &Path) -> Option<PathBuf> {
    let web = web_dist.parent()?;
    let root = web.parent()?;
    (web.file_name()? == "web"
        && web_dist.file_name()? == "dist"
        && root.join(CONFIG).is_file()
        && root.join(VITE).is_file())
    .then(|| root.to_path_buf())
}

/// `npm run build`, without npm in between. A failed build leaves the app running.
pub async fn build_ui(root: &Path) -> anyhow::Result<()> {
    let mut command = tokio::process::Command::new("node");
    command
        .args([VITE, "build", "--config", CONFIG])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(crate::ops::CREATE_NO_WINDOW);
    let child = command
        .spawn()
        .context("ビルドに失敗しました: node を起動できません")?;
    let pid = child.id();
    let Ok(output) = tokio::time::timeout(BUILD_TIMEOUT, child.wait_with_output()).await else {
        if let Some(pid) = pid {
            process::kill_tree(pid);
        }
        bail!("ビルドに失敗しました: 時間がかかりすぎます");
    };
    let output = output.context("ビルドに失敗しました")?;
    if !output.status.success() {
        let said = [output.stderr, output.stdout]
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .find_map(|text| {
                text.lines()
                    .rev()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| output.status.to_string());
        bail!("ビルドに失敗しました: {said}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_checkout_s_own_build_is_rebuilt() {
        let root = std::env::temp_dir().join(format!("ad-checkout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dist = root.join("web").join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        // An install: only the built files.
        assert_eq!(checkout(&dist), None);
        for file in [CONFIG, VITE] {
            let file = root.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }
        assert_eq!(checkout(&dist), Some(root.clone()));
        assert_eq!(checkout(&root.join("elsewhere")), None);
        std::fs::remove_dir_all(root).unwrap();
    }
}
