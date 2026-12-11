//! Command line and environment options, and the data folder's layout.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};

use crate::ops::remote;

/// The old app uses 47130 (47131 for phones) and its lab copy 47140, so both can run beside this one.
pub const DEFAULT_PORT: u16 = 47160;

pub const HOME_ENV: &str = "AGENT_PLANET_HOME";
pub const PORT_ENV: &str = "AGENT_PLANET_PORT";
pub const WEB_DIST_ENV: &str = "AGENT_PLANET_WEB_DIST";
pub const REMOTE_PORT_ENV: &str = "AGENT_PLANET_REMOTE_PORT";
pub const REMOTE_ADDRESSES_ENV: &str = "AGENT_PLANET_REMOTE_ADDRESSES";

#[derive(Clone, Debug)]
pub struct Options {
    /// Preferred port; any free one is used when it is taken. 0 asks for a free one.
    pub port: u16,
    pub home: PathBuf,
    pub web_dist: PathBuf,
    /// Also accept the Vite dev server's origin (`npx vite --config web/vite.config.ts`).
    pub dev: bool,
    pub open_window: bool,
    /// Stay up after the last window closed.
    pub keep_alive: bool,
    /// Where phones reach the app, when remote access is on.
    pub remote_port: u16,
    /// Listen for phones on these instead of the addresses Tailscale reports.
    pub remote_addresses: Option<Vec<Ipv4Addr>>,
}

#[derive(Debug)]
pub enum Command {
    Serve(Options),
    /// Prints the fingerprint this build would report at `/api/ping`, to compare with a running server.
    CodeStamp {
        web_dist: PathBuf,
    },
    Help,
}

pub const HELP: &str =
    "ad-server [launch] [--port <n>] [--remote-port <n>] [--no-open] [--keep-alive] [--dev]
          [--web-dist <dir>] [--code-stamp]
  launch                  start in the background, and return once it serves
  AGENT_PLANET_HOME       data folder (default: AgentPlanet in the user's app data, or an
                          existing AgentDeskPi, its former name)
  AGENT_PLANET_PORT       preferred port (default: 47160)
  AGENT_PLANET_WEB_DIST   built UI (default: web/dist beside the program, or of the source tree)
  AGENT_PLANET_CLAUDE     the claude to run (default: the one on the PATH)
  AGENT_PLANET_CODEX      full path of a Codex to run instead of the bundled one
  AGENT_PLANET_REMOTE_PORT        port for phones (default: 47161)
  AGENT_PLANET_REMOTE_ADDRESSES   addresses for phones instead of Tailscale's, comma
                                  separated; only this PC's loopback or Tailscale addresses
  AGENT_PLANET_UPDATE_REPO        owner/name of the GitHub repository to take updates from
                                  (default: Kansoku111/agent-planet, or update-source.json)";

pub fn parse(args: &[String], env: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Command> {
    let mut port = None;
    let mut remote_port = None;
    let mut web_dist = None;
    let (mut dev, mut no_open, mut keep_alive, mut stamp) = (false, false, false, false);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => port = Some(args.next().context("--port needs a number")?.clone()),
            "--remote-port" => {
                remote_port = Some(args.next().context("--remote-port needs a number")?.clone())
            }
            "--web-dist" => {
                web_dist = Some(PathBuf::from(
                    args.next().context("--web-dist needs a folder")?,
                ))
            }
            "--dev" => dev = true,
            "--no-open" => no_open = true,
            "--keep-alive" => keep_alive = true,
            "--code-stamp" => stamp = true,
            "--help" | "-h" => return Ok(Command::Help),
            other => bail!("unknown option: {other}\n{HELP}"),
        }
    }
    let set = |name: &str| env(name).filter(|value| !value.is_empty());
    let web_dist = absolute(
        &web_dist
            .or_else(|| set(WEB_DIST_ENV).map(PathBuf::from))
            .unwrap_or_else(default_web_dist),
    )?;
    if stamp {
        return Ok(Command::CodeStamp { web_dist });
    }
    let number = |text: Option<String>, default: u16| match text {
        Some(text) => text
            .parse()
            .with_context(|| format!("not a port number: {text}")),
        None => Ok(default),
    };
    let port = number(port.or_else(|| set(PORT_ENV)), DEFAULT_PORT)?;
    let remote_port = number(
        remote_port.or_else(|| set(REMOTE_PORT_ENV)),
        remote::DEFAULT_PORT,
    )?;
    let remote_addresses = set(REMOTE_ADDRESSES_ENV)
        .map(|list| addresses(&list))
        .transpose()?;
    let home = match set(HOME_ENV) {
        Some(home) => PathBuf::from(home),
        None => default_home(env)?,
    };
    let open_window = !no_open && !dev;
    Ok(Command::Serve(Options {
        port,
        home: absolute(&home)?,
        web_dist,
        dev,
        open_window,
        keep_alive: keep_alive || dev || !open_window,
        remote_port,
        remote_addresses,
    }))
}

/// Never an address others than this PC and the tailnet could reach.
fn addresses(list: &str) -> anyhow::Result<Vec<Ipv4Addr>> {
    list.split(',')
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| {
            text.parse::<Ipv4Addr>()
                .ok()
                .filter(|address| remote::allowed_override(*address))
                .with_context(|| {
                    format!("{REMOTE_ADDRESSES_ENV}: not a loopback or Tailscale address: {text}")
                })
        })
        .collect()
}

fn absolute(path: &Path) -> anyhow::Result<PathBuf> {
    std::path::absolute(path).with_context(|| format!("cannot resolve {}", path.display()))
}

/// The folder this app used under its former name. It is used where it is, not moved: saved tasks,
/// sandbox grants and Claude Code's transcripts are tied to the absolute paths inside it.
fn keep_former(new: PathBuf, former: &str) -> PathBuf {
    let old = new.with_file_name(former);
    if !new.exists() && old.is_dir() {
        old
    } else {
        new
    }
}

/// A folder of its own: the old app keeps its data in `AgentDesk`.
fn default_home(env: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<PathBuf> {
    let user = || {
        env(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from)
            .context("cannot find the home folder; set AGENT_PLANET_HOME")
    };
    if cfg!(windows) {
        let roaming = match env("APPDATA") {
            Some(dir) => PathBuf::from(dir),
            None => user()?.join("AppData").join("Roaming"),
        };
        Ok(keep_former(roaming.join("AgentPlanet"), "AgentDeskPi"))
    } else if cfg!(target_os = "macos") {
        let support = user()?.join("Library").join("Application Support");
        Ok(keep_former(support.join("AgentPlanet"), "AgentDeskPi"))
    } else {
        let config = match env("XDG_CONFIG_HOME") {
            Some(dir) => PathBuf::from(dir),
            None => user()?.join(".config"),
        };
        Ok(keep_former(config.join("agent-planet"), "agent-desk-pi"))
    }
}

/// `web/dist` beside one of the executable's parent folders, else in the source tree this was built from.
fn default_web_dist() -> PathBuf {
    let exe = std::env::current_exe().ok();
    exe.iter()
        .flat_map(|exe| exe.ancestors().skip(1))
        .map(|dir| dir.join("web").join("dist"))
        .find(|dist| dist.join("index.html").is_file())
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("..")
                .join("web")
                .join("dist")
        })
}

/// Where the user's own files for agents are, apart from the app's data folder. Tests point
/// these at their temporary folder, so that they never read the user's.
#[derive(Clone, Debug, Default)]
pub struct UserFolders {
    /// `~`, for `.codex` and `.claude`.
    pub home: Option<PathBuf>,
    /// What all agents share: `~/.agents`, or `DSH_AGENTS_HOME` as in the old app.
    pub agents: Option<PathBuf>,
}

impl UserFolders {
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Self {
        let set = |name: &str| {
            env(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let home = set(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
        let agents =
            set("DSH_AGENTS_HOME").or_else(|| home.as_ref().map(|home| home.join(".agents")));
        UserFolders { home, agents }
    }
}

/// Where this app keeps its data, all under one folder.
#[derive(Clone, Debug)]
pub struct AppPaths {
    pub home: PathBuf,
    /// Port, token and process id of the instance serving this folder.
    pub server_info: PathBuf,
    /// A launch waiting for a busy older instance to go idle.
    pub successor: PathBuf,
    /// Held (OS file lock) for as long as one process may write this folder.
    pub lock: PathBuf,
    /// "My PC": the working folder of tasks that belong to no project.
    pub my_pc: PathBuf,
    pub attachments: PathBuf,
}

impl AppPaths {
    pub fn new(home: &Path) -> Self {
        AppPaths {
            home: home.to_path_buf(),
            server_info: home.join("server.json"),
            successor: home.join("successor.json"),
            lock: home.join("owner.lock"),
            my_pc: home.join("my-pc"),
            attachments: home.join("attachments"),
        }
    }
}

/// Refuses the old app's data folder: writing `server.json` there would confuse it, and its data is
/// only ever to be read (imported).
pub fn assert_not_old_data(
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> anyhow::Result<()> {
    let old_env = env("AGENT_DESK_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let named = old_env.is_some_and(|old| same_folder(&old, home));
    if named || home.join("dsh-home").is_dir() {
        bail!(
            "{} は旧版の Agent Desk のデータフォルダーです。{HOME_ENV} には別のフォルダーを指定してください。",
            home.display()
        );
    }
    Ok(())
}

fn same_folder(a: &Path, b: &Path) -> bool {
    let normal = |path: &Path| {
        let path = std::fs::canonicalize(path)
            .or_else(|_| std::path::absolute(path))
            .unwrap_or_else(|_| path.to_path_buf());
        let text = path
            .to_string_lossy()
            .trim_end_matches(['/', '\\'])
            .to_string();
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    };
    normal(a) == normal(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str], vars: &[(&str, &str)]) -> anyhow::Result<Command> {
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        parse(&args, &move |name| {
            vars.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        })
    }

    fn serve(args: &[&str], vars: &[(&str, &str)]) -> Options {
        match run(args, vars).unwrap() {
            Command::Serve(options) => options,
            other => panic!("not serve: {other:?}"),
        }
    }

    const BASE: &[(&str, &str)] = &[
        ("APPDATA", "C:\\Users\\u\\AppData\\Roaming"),
        ("HOME", "/home/u"),
    ];

    #[test]
    fn defaults_are_apart_from_the_old_app() {
        let options = serve(&[], BASE);
        assert_eq!(options.port, 47160);
        assert!(options.open_window && !options.keep_alive && !options.dev);
        let last = options
            .home
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(last == "AgentPlanet" || last == "agent-planet", "{last}");
    }

    #[test]
    fn the_former_data_folder_is_kept_while_it_is_the_only_one() {
        let base = std::env::temp_dir().join(format!("ad-former-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (new, old) = (base.join("AgentPlanet"), base.join("AgentDeskPi"));
        assert_eq!(keep_former(new.clone(), "AgentDeskPi"), new);
        std::fs::create_dir_all(&old).unwrap();
        assert_eq!(keep_former(new.clone(), "AgentDeskPi"), old);
        std::fs::create_dir_all(&new).unwrap();
        assert_eq!(keep_former(new.clone(), "AgentDeskPi"), new);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn flags_and_environment() {
        let home = std::env::temp_dir().join("pi-home");
        let home_text = home.to_string_lossy().to_string();
        let options = serve(
            &["--no-open"],
            &[(HOME_ENV, &home_text), (PORT_ENV, "47001")],
        );
        assert_eq!(
            (options.port, options.open_window, options.keep_alive),
            (47001, false, true)
        );
        assert_eq!(options.home, home);
        let options = serve(
            &["--port", "0"],
            &[(HOME_ENV, &home_text), (PORT_ENV, "47001")],
        );
        assert_eq!(options.port, 0);
        assert!(run(&["--port", "x"], BASE).is_err());
        assert_eq!(options.remote_port, 47161);
        assert_eq!(options.remote_addresses, None);
        let phones = |list: &str| {
            run(
                &["--remote-port", "47999"],
                &[(HOME_ENV, &home_text), (REMOTE_ADDRESSES_ENV, list)],
            )
        };
        let Command::Serve(options) = phones("127.0.0.2, 100.64.0.1").unwrap() else {
            panic!()
        };
        assert_eq!(options.remote_port, 47999);
        assert_eq!(
            options.remote_addresses,
            Some(vec![
                "127.0.0.2".parse().unwrap(),
                "100.64.0.1".parse().unwrap()
            ])
        );
        assert!(phones("192.168.1.2").is_err());
        assert!(phones("0.0.0.0").is_err());
        assert!(run(&["--nope"], BASE).is_err());
    }

    #[test]
    fn the_shared_agents_folder_can_be_moved() {
        let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let folders = |moved: &str| {
            let moved = moved.to_string();
            UserFolders::from_env(&move |name| match name {
                "DSH_AGENTS_HOME" => Some(moved.clone()),
                other => (other == home).then(|| "/u".to_string()),
            })
        };
        assert_eq!(folders("").agents, Some(Path::new("/u").join(".agents")));
        assert_eq!(folders("/shared").agents, Some(PathBuf::from("/shared")));
        assert_eq!(folders("/shared").home, Some(PathBuf::from("/u")));
    }

    #[test]
    fn the_old_data_folder_is_refused() {
        let dir = std::env::temp_dir().join(format!("ad-server-old-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("dsh-home")).unwrap();
        assert!(assert_not_old_data(&dir, &|_| None).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
        let text = dir.to_string_lossy().to_string();
        assert!(
            assert_not_old_data(&dir, &|name| (name == "AGENT_DESK_HOME")
                .then(|| text.clone()))
            .is_err()
        );
        assert!(assert_not_old_data(&dir, &|_| None).is_ok());
    }
}
