//! `launch [options]`, behind AgentDeskPi.cmd and the shortcut (the old scripts/launch.mjs):
//! starts the server in the background and returns once it serves, or says that it does not.
//! The server's output goes to launcher.log in the data folder.

use std::io::Write as _;
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde::Deserialize;

use super::{source, update};
use crate::config::{self, AppPaths, Command};
use crate::instance::{ServerInfo, read_json};

const START_PATIENCE: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(200);
pub const LOG: &str = "launcher.log";
/// The log of the start before, which is where a crash is read.
pub const PREVIOUS_LOG: &str = "launcher.prev.log";

/// `successor.json`: a launch waiting for a busy older version to finish.
#[derive(Deserialize)]
struct Successor {
    pid: u32,
}

fn open_log(home: &Path) -> anyhow::Result<std::fs::File> {
    let (log, previous) = (home.join(LOG), home.join(PREVIOUS_LOG));
    let kept = match std::fs::rename(&log, &previous) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Some(error),
        _ => None,
    };
    // A log that could not be moved aside is appended to, so that nothing of it is lost.
    let mut options = std::fs::File::options();
    options.create(true).append(true);
    if kept.is_none() {
        std::fs::write(&log, "").context("cannot write launcher.log")?;
    }
    let mut file = options.open(&log).context("cannot write launcher.log")?;
    if let Some(error) = kept {
        let _ = writeln!(file, "cannot keep the previous log: {error}");
    }
    Ok(file)
}

/// An install's packages, before the server that uses them starts. The app runs without them
/// too (GP tasks and two built-in tools do not), so a failure does not stop the start.
async fn install_packages(root: &Path, log: &mut std::fs::File) {
    if !update::packages_needed(root) {
        return;
    }
    let _ = writeln!(log, "installing the app's packages (npm ci)");
    eprintln!("必要なパッケージをインストールしています（初回は数分かかります）");
    let failure = match update::install_packages(root, log).await {
        Ok(()) => return,
        Err(update::InstallError::NoNpm) => {
            "npm が見つかりません。Node.js を入れると、GP のタスクと一部の内蔵ツールが使えます"
                .to_string()
        }
        Err(update::InstallError::Failed(error)) => format!("{error:#}"),
    };
    let _ = writeln!(log, "{failure}");
    eprintln!("{failure}");
}

fn spawn(
    program: &Path,
    args: &[String],
    web_dist: Option<&Path>,
    log: &std::fs::File,
) -> anyhow::Result<Child> {
    let mut command = std::process::Command::new(program);
    command.args(args);
    // A copy in the data folder has no web/dist beside it: the checkout's is meant.
    if let Some(web_dist) = web_dist {
        command.env(config::WEB_DIST_ENV, web_dist);
    }
    command
        .stdin(Stdio::null())
        .stdout(log.try_clone().context("cannot write launcher.log")?)
        .stderr(log.try_clone().context("cannot write launcher.log")?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        // Its own invisible console, which the programs it runs share.
        command.creation_flags(super::CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    command.spawn().context("cannot start the server")
}

enum Started {
    Serving,
    /// A busy older version still serves; this one takes over when its tasks finish.
    Waiting,
    /// The instance that already serves showed its window.
    HandedOver,
    Failed,
}

async fn wait(paths: &AppPaths, child: &mut Child, patience: Duration) -> Started {
    let pid = child.id();
    let deadline = Instant::now() + patience;
    loop {
        if read_json::<ServerInfo>(&paths.server_info).is_some_and(|info| info.pid == pid) {
            return Started::Serving;
        }
        if read_json::<Successor>(&paths.successor).is_some_and(|waiting| waiting.pid == pid) {
            return Started::Waiting;
        }
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Started::HandedOver,
            Ok(Some(_)) | Err(_) => return Started::Failed,
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            // It must not come up later, behind the back of whoever started it.
            update::kill_tree(pid);
            let _ = child.wait();
            return Started::Failed;
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn start(args: &[String], env: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<i32> {
    let options = match config::parse(args, env)? {
        Command::Serve(options) => options,
        _ => {
            println!("{}", config::HELP);
            return Ok(0);
        }
    };
    config::assert_not_old_data(&options.home, env)?;
    let paths = AppPaths::new(&options.home);
    std::fs::create_dir_all(&paths.home).context("cannot create the data folder")?;
    let mut log = open_log(&paths.home)?;
    let mut program = std::env::current_exe().context("cannot find this executable")?;
    let mut web_dist = None;
    let mut copied = false;
    if let Some(root) = program.parent()
        && update::release::release_info(root).is_some()
    {
        install_packages(root, &mut log).await;
    } else if let Some(root) = source::checkout_of(&program) {
        // So that `cargo build` can replace the build while the app runs (src/ops/source.rs).
        match source::prepare(&paths.home, &program, &root) {
            Ok(copy) => {
                let built_ui = root.join("web").join("dist");
                if env(config::WEB_DIST_ENV).is_none_or(|value| value.is_empty()) {
                    web_dist = Some(built_ui);
                }
                program = copy;
                copied = true;
            }
            // It still runs, only "build and restart" cannot build the program then.
            Err(error) => {
                let _ = writeln!(log, "cannot run a copy of the program: {error:#}");
            }
        }
    }
    let mut child = spawn(&program, args, web_dist.as_deref(), &log)?;
    let started = wait(&paths, &mut child, START_PATIENCE).await;
    if copied && !matches!(started, Started::Failed) {
        // Not before: a restart starts the copy of the version before when this one fails.
        source::remove_old_copies(&paths.home, &program);
    }
    Ok(match started {
        Started::Serving => {
            println!("Agent Desk Pi を起動しました");
            0
        }
        Started::Waiting => {
            println!("実行中の版のタスクが終わると、新しい版に入れ替わります");
            0
        }
        Started::HandedOver => 0,
        Started::Failed => {
            eprintln!(
                "起動できませんでした。ログ: {}",
                paths.home.join(LOG).display()
            );
            1
        }
    })
}

/// The exit code.
pub async fn run(args: &[String], env: &dyn Fn(&str) -> Option<String>) -> i32 {
    start(args, env).await.unwrap_or_else(|error| {
        eprintln!("{error:#}");
        1
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_previous_log_is_kept() {
        let home = std::env::temp_dir().join(format!("ad-launch-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        writeln!(open_log(&home).unwrap(), "first").unwrap();
        writeln!(open_log(&home).unwrap(), "second").unwrap();
        let read = |name: &str| std::fs::read_to_string(home.join(name)).unwrap();
        assert_eq!(read(LOG), "second\n");
        assert_eq!(read(PREVIOUS_LOG), "first\n");
        std::fs::remove_dir_all(home).unwrap();
    }
}
