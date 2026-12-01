//! A stand-in for the `claude` CLI, for tests. The real one is never run in
//! tests: it would use the user's account. This one plays the parts Agent Planet
//! relies on: a terminal that runs the hooks passed with `--settings` and
//! writes a conversation file, `-p` with stream-json, and `auth status`.
//!
//! What it does follows the first word of a message (see [`terminal`] and
//! [`headless`]). It only writes under `CLAUDE_CONFIG_DIR`, never the real
//! Claude Code folder.
//!
//! Started with `--input-format` and no `-p`, it plays Antigravity's `agy` instead (see [`agy`]);
//! started as `acp`, agy's ACP server (see [`acp`]).

mod acp;
mod agy;
mod headless;
mod terminal;

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// A file for `agy update`: it writes the version it installed there, and `--version` says it.
/// While `<file>.hold` exists the update waits, and while `<file>.fail` exists it fails.
pub const AGY_VERSION_ENV: &str = "FAKE_AGY_VERSION_FILE";
/// A JSON line per start: what the fake was started with.
pub const LOG_ENV: &str = "FAKE_CLAUDE_LOG";
/// What `auth status` prints, and its exit code.
pub const AUTH_ENV: &str = "FAKE_CLAUDE_AUTH";
pub const AUTH_EXIT_ENV: &str = "FAKE_CLAUDE_AUTH_EXIT";
/// Milliseconds `auth status` takes.
pub const AUTH_WAIT_ENV: &str = "FAKE_CLAUDE_AUTH_WAIT_MS";
/// Set: the terminal first asks to trust the folder.
pub const TRUST_ENV: &str = "FAKE_CLAUDE_TRUST";

/// The whole program; returns its exit code.
pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The fake can be the hooks' program too, where there is no server.
    if let [only] = args.as_slice()
        && crate::hook_client::run(only)
    {
        return 0;
    }
    // `agy --version`, which the server asks at its start: the version read-only runs were
    // checked on.
    if args.len() == 1 && args[0] == "--version" {
        let updated =
            std::env::var_os(AGY_VERSION_ENV).and_then(|file| std::fs::read_to_string(file).ok());
        println!("{}", updated.as_deref().unwrap_or("1.5.20"));
        return 0;
    }
    if args.len() == 1
        && args[0] == "update"
        && let Some(file) = std::env::var_os(AGY_VERSION_ENV)
    {
        return agy_update(&PathBuf::from(file));
    }
    // `agy models`, which the server runs at its start. Not logged, so that the tests' first
    // start stays the one they made.
    if args.first().map(String::as_str) == Some("models") {
        if std::env::var_os("FAKE_AGY_MODELS_FAIL").is_some() {
            return 1;
        }
        println!(
            "Fetching available models...\ngemini-test-high\tGemini Test (High)\ngemini-test-low\tGemini Test (Low)"
        );
        if std::env::var_os("FAKE_AGY_PUBLIC_MODELS").is_some() {
            println!("gemini-4-neon-high\tGemini 4 Neon (High)");
        }
        return 0;
    }
    log_start(&args);
    if args.first().map(String::as_str) == Some("auth") {
        return auth_status();
    }
    if args.first().map(String::as_str) == Some("acp") {
        return acp::run();
    }
    if args.iter().any(|arg| arg == "--input-format") && !args.iter().any(|arg| arg == "-p") {
        return agy::run(&args);
    }
    let flags = Flags::parse(&args);
    if flags.print {
        headless::run(flags)
    } else {
        terminal::run(flags)
    }
}

/// `agy update`, printing in the order agy 1.5.21 does: the reason of a failure comes last.
fn agy_update(file: &Path) -> i32 {
    println!("⟳ Checking for updates... (current version 1.5.20)");
    while file.with_extension("hold").exists() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if file.with_extension("fail").exists() {
        eprintln!("ERROR: logging before google.Init: Failed to check for updates");
        eprintln!("Error: failed to check for updates: failed to fetch manifest");
        return 1;
    }
    if std::fs::write(file, "1.5.21").is_err() {
        return 1;
    }
    println!("✓ Updated to 1.5.21");
    0
}

#[derive(Debug, Default)]
struct Flags {
    session: String,
    resumed: bool,
    fork_from: Option<String>,
    print: bool,
    model: Option<String>,
    settings: Option<PathBuf>,
    prompt: Option<String>,
}

impl Flags {
    fn parse(args: &[String]) -> Flags {
        let mut flags = Flags::default();
        let mut rest = args.iter().peekable();
        while let Some(arg) = rest.next() {
            let mut value = || rest.next().cloned().unwrap_or_default();
            match arg.as_str() {
                "--session-id" => flags.session = value(),
                "--resume" => {
                    let resumed = value();
                    flags.resumed = true;
                    if flags.session.is_empty() {
                        flags.session = resumed;
                    }
                }
                "--fork-session" => {
                    // `--resume old --fork-session --session-id new`
                    flags.fork_from = Some(flags.session.clone());
                    flags.session.clear();
                }
                "-p" | "--print" => flags.print = true,
                "--model" => flags.model = Some(value()),
                "--settings" => flags.settings = Some(PathBuf::from(value())),
                "--effort"
                | "--append-system-prompt"
                | "--append-system-prompt-file"
                | "--input-format"
                | "--output-format"
                | "--permission-prompts"
                | "--permission-mode"
                | "--tools" => {
                    value();
                }
                "--mcp-config" | "--disallowedTools" | "--allowedTools" => {
                    value();
                }
                other if other.starts_with('-') => {}
                other => flags.prompt = Some(other.to_string()),
            }
        }
        flags
    }
}

fn log_start(args: &[String]) {
    if std::env::var_os(LOG_ENV).is_none() {
        return;
    }
    let env: serde_json::Map<String, Value> = std::env::vars()
        .filter(|(name, _)| {
            name.starts_with("CLAUDE") || name.starts_with("AGENT_DESK") || name == "TERM"
        })
        // The hooks' secret is not for logs, even in tests.
        .filter(|(name, _)| name != crate::hook_client::SECRET_ENV)
        .map(|(name, value)| (name, Value::String(value)))
        .collect();
    log_line(json!({
        "args": args,
        "cwd": std::env::current_dir().ok(),
        "env": env,
    }));
}

/// A line of the log named by [`LOG_ENV`].
fn log_line(line: Value) {
    let Some(file) = std::env::var_os(LOG_ENV) else {
        return;
    };
    if let Ok(mut log) = OpenOptions::new().create(true).append(true).open(file) {
        // In one write: `writeln!` writes a value piece by piece, and two fakes running at
        // once would mix their lines.
        let _ = log.write_all(format!("{line}\n").as_bytes());
    }
}

fn auth_status() -> i32 {
    let reply = std::env::var(AUTH_ENV).unwrap_or_else(|_| {
        json!({ "loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty" })
            .to_string()
    });
    if let Some(wait) = std::env::var(AUTH_WAIT_ENV)
        .ok()
        .and_then(|wait| wait.parse().ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(wait));
    }
    println!("{reply}");
    std::env::var(AUTH_EXIT_ENV)
        .ok()
        .and_then(|code| code.parse().ok())
        .unwrap_or(0)
}

fn timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}
