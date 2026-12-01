//! Finding `claude` and starting it: which program, which environment (the old
//! server/terminal-helpers.js and claude-code-mode.js).

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

use regex::Regex;

use crate::screen::Size;

pub const DEFAULT_TITLE: &str = "Claude Code";
const TITLE_MAX: usize = 120;
const MAX_COLS: u16 = 500;
const MAX_ROWS: u16 = 200;

/// Switched on only after Claude Code recorded the user's consent itself: its
/// first start asks, and a message typed into that screen would answer it.
/// Agent Planet never writes the consent.
pub const CODE_MODE_ENV: &str = "CLAUDE_CODE_EXPERIMENTAL_CODE_MODE";
pub const SUBAGENT_MODEL_ENV: &str = "CLAUDE_CODE_SUBAGENT_MODEL";
pub const SUBAGENT_MODEL_FORCE_ENV: &str = "CLAUDE_CODE_SUBAGENT_MODEL_FORCE";

/// How long Claude Code waits for the API's response headers before it sends
/// the request again (its own default is 180 s). A request on a connection that
/// went stale while the task sat idle gets no answer at all, and the first
/// message after a pause looked lost.
const FIRST_BYTE_TIMEOUT_ENV: &str = "CLAUDE_STREAM_FIRST_BYTE_TIMEOUT_MS";
const FIRST_BYTE_TIMEOUT_MS: &str = "30000";

/// Set by a Claude Code that started this server (a child `claude` would think
/// it is nested), and what Agent Planet gives its own Claude Code tasks.
const SESSION_MARKERS: [&str; 14] = [
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_PID",
    "CLAUDE_EFFORT",
    "AGENT_DESK_TERMINAL_HOOK",
    "AGENT_DESK_TERMINAL_ID",
    "AGENT_DESK_TERMINAL_SECRET",
    "AGENT_DESK_SUBAGENT_EFFORT",
];
/// That session's own choices. A server started from a task passed them on, so
/// every task it launched ran in Code Mode with its subagents on that model
/// whatever the settings said. Dropped only under such a session: set anywhere
/// else they are the user's own configuration of Claude Code.
const SESSION_CHOICES: [&str; 3] = [CODE_MODE_ENV, SUBAGENT_MODEL_ENV, SUBAGENT_MODEL_FORCE_ENV];

/// An environment. Names ignore case on Windows, as the system's do.
#[derive(Debug, Clone, Default)]
pub struct Env {
    entries: Vec<(OsString, OsString)>,
}

fn same_name(a: &std::ffi::OsStr, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

impl Env {
    pub fn current() -> Env {
        Env {
            entries: std::env::vars_os().collect(),
        }
    }

    pub fn from_pairs<I, K, V>(pairs: I) -> Env
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        Env {
            entries: pairs
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        }
    }

    /// The value, when it is set to something readable and not empty.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(entry, _)| same_name(entry, name))
            .and_then(|(_, value)| value.to_str())
            .filter(|value| !value.is_empty())
    }

    pub fn remove(&mut self, name: &str) {
        self.entries.retain(|(entry, _)| !same_name(entry, name));
    }

    pub fn set(&mut self, name: &str, value: impl Into<OsString>) {
        self.remove(name);
        self.entries.push((name.into(), value.into()));
    }

    pub fn entries(&self) -> &[(OsString, OsString)] {
        &self.entries
    }

    pub fn into_entries(self) -> Vec<(OsString, OsString)> {
        self.entries
    }

    /// Removes what a `claude` this process starts must not inherit.
    pub fn remove_session_markers(&mut self) {
        let nested = self.get("CLAUDECODE").is_some();
        for name in SESSION_MARKERS {
            self.remove(name);
        }
        if nested {
            for name in SESSION_CHOICES {
                self.remove(name);
            }
        }
    }

    /// The terminal Claude Code runs in.
    pub fn set_terminal(&mut self) {
        self.set("TERM", "xterm-256color");
        self.set("COLORTERM", "truecolor");
        if self.get(FIRST_BYTE_TIMEOUT_ENV).is_none() {
            self.set(FIRST_BYTE_TIMEOUT_ENV, FIRST_BYTE_TIMEOUT_MS);
        }
    }
}

/// The user's home folder.
pub fn home_dir(env: &Env) -> Option<PathBuf> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    env.get(name).map(PathBuf::from)
}

/// Claude Code's data folder: conversations, agents, skills and sessions.
pub fn claude_home(env: &Env) -> Option<PathBuf> {
    env.get("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| Some(home_dir(env)?.join(".claude")))
}

/// Claude Code keeps its global state beside, not inside, its data folder.
pub fn claude_config_file(env: &Env) -> Option<PathBuf> {
    let dir = env
        .get("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| home_dir(env))?;
    Some(dir.join(".claude.json"))
}

type Stamp = (SystemTime, u64);

/// Whether the user already answered "Yes" on Claude Code's Code Mode screen.
/// The file is large and rewritten often, so reads are cached by its stamp.
pub fn code_mode_consented(config: &Path) -> bool {
    static CACHE: LazyLock<Mutex<HashMap<PathBuf, (Stamp, bool)>>> = LazyLock::new(Mutex::default);
    let Ok(stat) = std::fs::metadata(config) else {
        return false;
    };
    let stamp = (
        stat.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        stat.len(),
    );
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((seen, value)) = cache.get(config)
        && *seen == stamp
    {
        return *value;
    }
    let value = std::fs::read(config)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|state| state["codeModeCaveatsAcceptedV1"] == true);
    cache.insert(config.to_path_buf(), (stamp, value));
    value
}

/// Where `claude` is installed: PATH first, then the native and npm
/// installers' folders.
pub fn find_claude(env: &Env, exists: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["claude.exe", "claude.cmd"]
    } else {
        &["claude"]
    };
    let mut dirs: Vec<PathBuf> = path_dirs(env);
    if let Some(home) = home_dir(env) {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join(".claude").join("local"));
    }
    if cfg!(windows)
        && let Some(data) = env.get("APPDATA")
    {
        dirs.push(Path::new(data).join("npm"));
    }
    dirs.iter()
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|file| exists(file))
}

pub(crate) fn path_dirs(env: &Env) -> Vec<PathBuf> {
    let separator = if cfg!(windows) { ';' } else { ':' };
    env.get("PATH")
        .unwrap_or_default()
        .split(separator)
        .filter(|dir| !dir.is_empty())
        .map(|dir| {
            let dir = dir
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
                .unwrap_or(dir);
            PathBuf::from(dir)
        })
        .collect()
}

/// The program and arguments that start `claude`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub program: PathBuf,
    pub args: Vec<String>,
}

/// An npm install on Windows is a `.cmd` shim. What it runs is started
/// directly, since cmd.exe mangles quoted arguments; cmd.exe is used only when
/// that is not found, and only with arguments it passes on unchanged.
pub fn command_for(
    claude: &Path,
    args: Vec<String>,
    env: &Env,
    exists: &dyn Fn(&Path) -> bool,
) -> Result<Command, String> {
    let shim = cfg!(windows)
        && claude
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("cmd"));
    if !shim {
        return Ok(Command {
            program: claude.to_path_buf(),
            args,
        });
    }
    let beside = claude.parent().unwrap_or(Path::new(""));
    let package = beside
        .join("node_modules")
        .join("@anthropic-ai")
        .join("claude-code");
    let native = package.join("bin").join("claude.exe");
    if exists(&native) {
        return Ok(Command {
            program: native,
            args,
        });
    }
    let script = package.join("cli.js");
    if exists(&script) {
        // The shim prefers the node beside it, then the one on PATH.
        let node = std::iter::once(beside.to_path_buf())
            .chain(path_dirs(env))
            .map(|dir| dir.join("node.exe"))
            .find(|node| exists(node));
        if let Some(node) = node {
            let mut all = vec![script.to_string_lossy().into_owned()];
            all.extend(args);
            return Ok(Command {
                program: node,
                args: all,
            });
        }
    }
    if args
        .iter()
        .any(|arg| arg.contains(['&', '|', '<', '>', '^', '%', '!', '"', '\r', '\n']))
    {
        return Err(format!(
            "{} は cmd.exe 経由でしか起動できないため、この内容は渡せません。Claude Code をネイティブ版で入れ直してください。",
            claude.display()
        ));
    }
    let program = env
        .get("ComSpec")
        .unwrap_or(r"C:\Windows\System32\cmd.exe")
        .into();
    let mut all = vec![
        "/d".to_string(),
        "/c".to_string(),
        claude.to_string_lossy().into_owned(),
    ];
    all.extend(args);
    Ok(Command { program, args: all })
}

pub fn valid_model(name: &str) -> bool {
    static MODEL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^[a-z0-9][a-z0-9.\-\[\]]{0,79}$").expect("a valid pattern")
    });
    MODEL.is_match(name)
}

/// The terminal size a viewer asked for, kept within bounds.
pub fn clamp_size(size: Option<&serde_json::Value>) -> Size {
    let side = |name: &str, low: u16, high: u16, fallback: u16| {
        size.and_then(|size| size.get(name))
            .and_then(serde_json::Value::as_f64)
            .map(f64::floor)
            .filter(|value| *value != 0.0 && value.is_finite())
            .map_or(fallback, |value| {
                value.clamp(f64::from(low), f64::from(high)) as u16
            })
    };
    Size {
        cols: side("cols", 10, MAX_COLS, 100),
        rows: side("rows", 4, MAX_ROWS, 30),
    }
}

/// The task name from the title Claude Code gives its terminal ("✳ Fix the
/// login"); empty for its default, and for the program's path Windows sets
/// first.
pub fn clean_title(raw: &str) -> String {
    static PATH_LIKE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^([a-z]:)?[\\/]|\.(exe|cmd)$").expect("a valid pattern"));
    static LEADING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[^\p{L}\p{N}]+").expect("a valid pattern"));
    let text = raw.trim();
    if PATH_LIKE.is_match(text) {
        return String::new();
    }
    let title: String = LEADING
        .replace(text, "")
        .trim()
        .chars()
        .take(TITLE_MAX)
        .collect();
    if title.eq_ignore_ascii_case("claude") || title.eq_ignore_ascii_case("claude code") {
        return String::new();
    }
    title
}

/// A title the user typed.
pub fn user_title(raw: &str) -> Option<String> {
    let title: String = raw.trim().chars().take(TITLE_MAX).collect();
    Some(title).filter(|title| !title.is_empty())
}

/// The user's custom instructions, framed so Claude knows whose they are.
/// Empty when there are none.
pub fn instructions_section(text: &str) -> String {
    let body = text.trim();
    if body.is_empty() {
        return String::new();
    }
    format!(
        "# User instructions\n\nThe user wrote these standing instructions in Agent Planet's settings. Read them before you start any task and follow them in every reply and action. A request the user makes in the conversation takes precedence when the two conflict.\n\n<user_instructions>\n{body}\n</user_instructions>"
    )
}

/// The user's agents (`<claude home>/agents/*.md`) whose model only a proxy
/// routes, such as opencodex's `ocx-gpt-…`. Without ANTHROPIC_BASE_URL the
/// model never reaches the proxy: Claude Code runs the agent on whatever model
/// the call names (often Haiku) while its description promises another.
pub fn unrouted_agents(claude_home: &Path, env: &Env) -> Vec<String> {
    static FRONT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^---\r?\n((?s:.*?))\r?\n---").expect("a valid pattern"));
    static NAME: LazyLock<Regex> = LazyLock::new(|| field("name"));
    static MODEL: LazyLock<Regex> = LazyLock::new(|| field("model"));
    fn field(key: &str) -> Regex {
        Regex::new(&format!(
            r#"(?m)^{key}:[ \t]*["']?([^"'\r\n]+?)["']?[ \t\r]*$"#
        ))
        .expect("a valid pattern")
    }
    if env.get("ANTHROPIC_BASE_URL").is_some() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(claude_home.join("agents")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".md"))
        .filter_map(|entry| {
            let text = std::fs::read_to_string(entry.path()).ok()?;
            let front = FRONT.captures(&text)?.get(1)?.as_str();
            let name = NAME.captures(front)?.get(1)?.as_str().to_string();
            let model = MODEL.captures(front)?.get(1)?.as_str();
            model
                .to_ascii_lowercase()
                .starts_with("claude-ocx-")
                .then_some(name)
        })
        .collect();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        Env::from_pairs(pairs.iter().copied())
    }

    #[test]
    fn markers_of_a_parent_session_are_removed() {
        let mut nested = env(&[
            ("CLAUDECODE", "1"),
            ("CLAUDE_CODE_SESSION_ID", "s"),
            ("AGENT_DESK_TERMINAL_SECRET", "x"),
            ("CLAUDE_CODE_EXPERIMENTAL_CODE_MODE", "1"),
            ("CLAUDE_CODE_SUBAGENT_MODEL", "m"),
            ("ANTHROPIC_API_KEY", "kept"),
            ("PATH", "p"),
        ]);
        nested.remove_session_markers();
        let names: Vec<_> = nested.entries().iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(names, ["ANTHROPIC_API_KEY", "PATH"]);
        // Outside such a session the choices are the user's own.
        let mut own = env(&[("CLAUDE_CODE_SUBAGENT_MODEL", "m"), ("CLAUDE_PID", "3")]);
        own.remove_session_markers();
        assert_eq!(own.get("CLAUDE_CODE_SUBAGENT_MODEL"), Some("m"));
        assert_eq!(own.get("CLAUDE_PID"), None);

        let mut terminal = env(&[("CLAUDE_STREAM_FIRST_BYTE_TIMEOUT_MS", "5")]);
        terminal.set_terminal();
        assert_eq!(terminal.get("TERM"), Some("xterm-256color"));
        assert_eq!(
            terminal.get("CLAUDE_STREAM_FIRST_BYTE_TIMEOUT_MS"),
            Some("5")
        );
        let mut fresh = Env::default();
        fresh.set_terminal();
        assert_eq!(
            fresh.get("CLAUDE_STREAM_FIRST_BYTE_TIMEOUT_MS"),
            Some("30000")
        );
    }

    #[cfg(windows)]
    #[test]
    fn claude_is_found_on_path_and_in_the_installers_folders() {
        let env = env(&[
            ("Path", r#"C:\first;"C:\quoted dir";"#),
            ("USERPROFILE", r"C:\Users\u"),
            ("APPDATA", r"C:\Users\u\AppData\Roaming"),
        ]);
        let find = |present: &[&str]| {
            let present: Vec<PathBuf> = present.iter().map(PathBuf::from).collect();
            find_claude(&env, &|file| present.iter().any(|p| p == file))
        };
        assert_eq!(
            find(&[
                r"C:\quoted dir\claude.cmd",
                r"C:\Users\u\.local\bin\claude.exe"
            ]),
            Some(PathBuf::from(r"C:\quoted dir\claude.cmd"))
        );
        assert_eq!(
            find(&[r"C:\first\claude.cmd", r"C:\first\claude.exe"]),
            Some(PathBuf::from(r"C:\first\claude.exe"))
        );
        assert_eq!(
            find(&[r"C:\Users\u\AppData\Roaming\npm\claude.cmd"]),
            Some(PathBuf::from(r"C:\Users\u\AppData\Roaming\npm\claude.cmd"))
        );
        assert_eq!(find(&[]), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_cmd_shim_is_run_without_cmd_when_possible() {
        let env = env(&[("PATH", r"C:\node"), ("ComSpec", r"C:\cmd.exe")]);
        let shim = Path::new(r"C:\npm\claude.cmd");
        let run = |args: &[&str], present: &[&str]| {
            let present: Vec<PathBuf> = present.iter().map(PathBuf::from).collect();
            let args = args.iter().map(|a| a.to_string()).collect();
            command_for(shim, args, &env, &|file| present.iter().any(|p| p == file))
        };
        let script = r"C:\npm\node_modules\@anthropic-ai\claude-code\cli.js";
        let node = run(&["a&b"], &[script, r"C:\node\node.exe"]).unwrap();
        assert_eq!(node.program, PathBuf::from(r"C:\node\node.exe"));
        assert_eq!(node.args, [script, "a&b"]);
        let native = r"C:\npm\node_modules\@anthropic-ai\claude-code\bin\claude.exe";
        let direct = run(&["x"], &[native, script]).unwrap();
        assert_eq!(
            (direct.program, direct.args),
            (native.into(), vec!["x".to_string()])
        );
        let cmd = run(&["--settings", r"C:\s.json"], &[]).unwrap();
        assert_eq!(cmd.program, PathBuf::from(r"C:\cmd.exe"));
        assert_eq!(
            cmd.args,
            ["/d", "/c", r"C:\npm\claude.cmd", "--settings", r"C:\s.json"]
        );
        assert!(run(&["say & run"], &[]).is_err());
        let exe = command_for(Path::new(r"C:\x\claude.exe"), vec![], &env, &|_| false).unwrap();
        assert_eq!(exe.program, PathBuf::from(r"C:\x\claude.exe"));
    }

    #[test]
    fn titles_and_sizes_are_cleaned() {
        assert_eq!(clean_title("✳ Fix the login "), "Fix the login");
        assert_eq!(clean_title("⠐ 日本語の題"), "日本語の題");
        for none in [
            r"C:\WINDOWS\system32\cmd.exe",
            "/usr/bin/x",
            "claude.cmd",
            "✳ Claude Code",
            "Claude",
            "✳ ",
        ] {
            assert_eq!(clean_title(none), "", "{none}");
        }
        assert_eq!(clean_title(&"あ".repeat(200)).chars().count(), 120);
        assert_eq!(user_title("  "), None);

        let size = |value: serde_json::Value| {
            let size = clamp_size(Some(&value));
            (size.cols, size.rows)
        };
        assert_eq!(size(json!({ "cols": 80.9, "rows": 24 })), (80, 24));
        assert_eq!(size(json!({ "cols": 3, "rows": 1000 })), (10, 200));
        assert_eq!(size(json!({ "cols": 0, "rows": "x" })), (100, 30));
        assert_eq!(
            clamp_size(None),
            Size {
                cols: 100,
                rows: 30
            }
        );
        for good in ["opus", "claude-opus-5-5", "sonnet[1m]", "Haiku"] {
            assert!(valid_model(good), "{good}");
        }
        for bad in ["", "-x", "a b", "a;b", &"a".repeat(81)] {
            assert!(!valid_model(bad), "{bad}");
        }
    }

    #[test]
    fn consent_and_unrouted_agents_are_read_from_claude_files() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(".claude.json");
        assert!(!code_mode_consented(&config));
        std::fs::write(&config, r#"{"codeModeCaveatsAcceptedV1":true}"#).unwrap();
        assert!(code_mode_consented(&config));
        std::fs::write(&config, r#"{"codeModeCaveatsAcceptedV1":false, "x": 1}"#).unwrap();
        assert!(!code_mode_consented(&config));

        let agents = dir.path().join("agents");
        std::fs::create_dir(&agents).unwrap();
        std::fs::write(
            agents.join("gpt.md"),
            "---\r\nname: ocx-gpt\r\ndescription: d\r\nmodel: \"claude-ocx-gpt-6\"\r\n---\r\nbody",
        )
        .unwrap();
        std::fs::write(
            agents.join("b.md"),
            "---\nname: 'b-agent'\nmodel: CLAUDE-OCX-x\n---\n",
        )
        .unwrap();
        std::fs::write(
            agents.join("real.md"),
            "---\nname: real\nmodel: opus\n---\n",
        )
        .unwrap();
        std::fs::write(agents.join("none.md"), "name: x\nmodel: claude-ocx-y\n").unwrap();
        assert_eq!(
            unrouted_agents(dir.path(), &Env::default()),
            ["b-agent", "ocx-gpt"]
        );
        let proxied = env(&[("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")]);
        assert!(unrouted_agents(dir.path(), &proxied).is_empty());

        let home = env(&[
            ("CLAUDE_CONFIG_DIR", "cfg"),
            ("HOME", "h"),
            ("USERPROFILE", "h"),
        ]);
        assert_eq!(claude_home(&home), Some(PathBuf::from("cfg")));
        assert_eq!(
            claude_config_file(&home),
            Some(Path::new("cfg").join(".claude.json"))
        );
        let plain = env(&[("HOME", "h"), ("USERPROFILE", "h")]);
        assert_eq!(claude_home(&plain), Some(Path::new("h").join(".claude")));
        assert_eq!(
            claude_config_file(&plain),
            Some(Path::new("h").join(".claude.json"))
        );
    }

    #[test]
    fn instructions_are_framed_only_when_there_are_some() {
        assert_eq!(instructions_section("  \n"), "");
        let framed = instructions_section(" 日本語で答える \n");
        assert!(framed.starts_with("# User instructions\n\nThe user wrote"));
        assert!(framed.ends_with("<user_instructions>\n日本語で答える\n</user_instructions>"));
    }
}
