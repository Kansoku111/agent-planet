//! The fake's interactive terminal. A message's first word picks what happens:
//! `work` (runs until Esc), `ask` (AskUserQuestion), `approve` (an approval on
//! screen), `subagent` and `subagent-done`, `nostop` (a turn that ends without
//! its Stop hook), `limit` (a turn a used up usage limit stops), `/quit`; anything
//! else is answered with an echo.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

use serde_json::{Value, json};

use super::{Flags, TRUST_ENV, new_id, timestamp};

/// The questions `ask` asks.
fn questions() -> Value {
    json!({ "questions": [
        { "question": "どの色が好みですか？", "header": "Color", "multiSelect": false,
          "options": [{ "label": "Red", "description": "赤" }, { "label": "Blue", "description": "青" }] },
    ] })
}

const APPROVAL: &str = "\r\n──────────────────────────────────────────────────\r\n \
Bash command\r\n \
rm -r ./test-dir\r\n \
Do you want to proceed?\r\n \
❯ 1. Yes\r\n   \
2. No\r\n\r\n \
Esc to cancel\r\n";

enum Input {
    Typed(String),
    /// What the question hook printed.
    Decided(String),
    Closed,
}

enum Key {
    Escape,
    Enter,
    Redraw,
    Text(String),
    Paste(String),
}

/// Splits what arrived into keys, keeping an unfinished sequence.
fn keys(buffer: &mut String) -> Vec<Key> {
    const PASTE: &str = "\x1b[200~";
    const PASTE_END: &str = "\x1b[201~";
    let mut keys = Vec::new();
    loop {
        let Some(first) = buffer.chars().next() else {
            return keys;
        };
        if let Some(rest) = buffer.strip_prefix(PASTE) {
            let Some(end) = rest.find(PASTE_END) else {
                return keys;
            };
            keys.push(Key::Paste(rest[..end].replace('\r', "\n")));
            buffer.drain(..PASTE.len() + end + PASTE_END.len());
        } else if first == '\x1b' {
            let Some(rest) = buffer.strip_prefix("\x1b[") else {
                keys.push(Key::Escape);
                buffer.drain(..1);
                continue;
            };
            // Another sequence (an arrow, a terminal's report): skipped.
            let Some(end) = rest.find(|ch: char| ('@'..='~').contains(&ch)) else {
                return keys;
            };
            buffer.drain(..2 + end + 1);
        } else {
            keys.push(match first {
                '\r' => Key::Enter,
                '\x0c' => Key::Redraw,
                other => Key::Text(other.to_string()),
            });
            buffer.drain(..first.len_utf8());
        }
    }
}

#[derive(Default)]
enum Mode {
    #[default]
    Idle,
    Trust,
    Working,
    Approval,
    Question(Child),
}

struct Terminal {
    flags: Flags,
    /// Only under `CLAUDE_CONFIG_DIR`.
    transcript: Option<PathBuf>,
    hooks: Value,
    mode: Mode,
    line: String,
    events: Sender<Input>,
    replies: u32,
}

fn show(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// A hook's command as `settings` writes it: the quoted program, then its
/// arguments.
fn hook_command(command: &str) -> Option<Command> {
    let (program, rest) = command.strip_prefix('"')?.split_once('"')?;
    let mut hook = Command::new(program);
    hook.args(rest.split_whitespace())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Some(hook)
}

/// The project folder Claude Code keeps a folder's conversations in.
fn project_folder(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect()
}

impl Terminal {
    fn commands(&self, event: &str, tool: Option<&str>) -> Vec<String> {
        self.hooks[event]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| match entry["matcher"].as_str() {
                Some(matcher) => tool.is_some_and(|tool| matcher.split('|').any(|m| m == tool)),
                None => true,
            })
            .filter_map(|entry| entry["hooks"].as_array())
            .flatten()
            .filter_map(|hook| hook["command"].as_str().map(str::to_string))
            .collect()
    }

    fn event(&self, name: &str, extra: Value) -> Value {
        let mut event = json!({
            "hook_event_name": name,
            "session_id": self.flags.session,
            "transcript_path": self.transcript,
            "cwd": std::env::current_dir().ok(),
        });
        if let (Some(fields), Value::Object(extra)) = (event.as_object_mut(), extra) {
            fields.extend(extra);
        }
        event
    }

    /// Runs the hooks of one event and waits for them, as Claude Code does.
    fn run_hooks(&self, name: &str, extra: Value) {
        let event = self.event(name, extra).to_string();
        for command in self.commands(name, None) {
            let Some(mut hook) = hook_command(&command) else {
                continue;
            };
            if let Ok(mut child) = hook.spawn() {
                if let Some(mut input) = child.stdin.take() {
                    let _ = input.write_all(event.as_bytes());
                }
                if let Ok(output) = child.wait_with_output()
                    && matches!(name, "UserPromptSubmit" | "PreToolUse")
                    && let Ok(reply) = serde_json::from_slice::<Value>(&output.stdout)
                {
                    super::log_line(json!({ "submit": reply["hookSpecificOutput"] }));
                }
            }
        }
    }

    fn record(&self, mut entry: Value) {
        let Some(file) = &self.transcript else { return };
        entry["uuid"] = json!(new_id());
        entry["timestamp"] = json!(timestamp());
        entry["sessionId"] = json!(self.flags.session);
        if let Some(folder) = file.parent() {
            let _ = std::fs::create_dir_all(folder);
        }
        // Claude Code writes these keys first, and the reader looks for them
        // before it parses a line.
        let first = if entry["type"] == "system" {
            "\"type\":\"system\""
        } else {
            "\"parentUuid\":null"
        };
        let line = format!("{{{first},{}", &entry.to_string()[1..]);
        if let Ok(mut handle) = OpenOptions::new().create(true).append(true).open(file) {
            let _ = writeln!(handle, "{line}");
        }
    }

    fn record_user(&self, content: Value) {
        self.record(json!({ "type": "user", "message": { "role": "user", "content": content } }));
    }

    fn record_answer(&mut self, text: &str) {
        self.replies += 1;
        self.record(json!({ "type": "assistant", "message": {
            "id": format!("msg_{}_{}", self.flags.session, new_id()),
            "role": "assistant",
            "model": self.flags.model.as_deref().unwrap_or("claude-fake"),
            "content": [{ "type": "text", "text": text }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 100, "output_tokens": 20 },
        } }));
    }

    fn prompt(&self) {
        show("\r\n> ");
    }

    /// The turn's reply, its end in the conversation file and the Stop hook.
    fn finish(&mut self, text: &str, stop_hook: bool) {
        show(&format!("\r\n● {text}"));
        self.record_answer(text);
        self.record(json!({ "type": "system", "subtype": "turn_duration", "durationMs": 10 }));
        if stop_hook {
            self.run_hooks("Stop", json!({ "last_assistant_message": text }));
        }
        self.mode = Mode::Idle;
        self.prompt();
    }

    /// `false` ends the program.
    fn submit(&mut self, text: String) -> bool {
        let first = text.split_whitespace().next().unwrap_or("").to_string();
        match first.as_str() {
            "" => return true,
            "/quit" => return false,
            "subagent-done" => {
                self.run_hooks("SubagentStop", json!({ "agent_id": "a1" }));
                show("\r\nsubagent finished");
                self.prompt();
                return true;
            }
            _ => {}
        }
        self.run_hooks(
            "UserPromptSubmit",
            json!({ "prompt": text, "permission_mode": "default" }),
        );
        let hold =
            text.starts_with("[Agent Desk: 引き継ぎ /") && Path::new("hold-handoff").exists();
        self.record_user(json!(text));
        if text.starts_with("[Agent Desk: 引き継ぎ /") && !hold {
            self.run_hooks("PreToolUse", json!({"tool_name":"Read"}));
        }
        match if hold { "work" } else { first.as_str() } {
            "limit" => {
                show("\r\n⎿ You've hit your limit · resets 3pm");
                self.run_hooks(
                    "StopFailure",
                    json!({ "error": "rate_limit",
                        "error_details": "You've hit your limit · resets 3pm" }),
                );
                self.mode = Mode::Idle;
                self.prompt();
            }
            "work" => {
                show("\r\n● Working… (esc to interrupt)");
                self.mode = Mode::Working;
            }
            "approve" => {
                show(APPROVAL);
                self.mode = Mode::Approval;
                self.run_hooks(
                    "Notification",
                    json!({ "notification_type": "permission_prompt", "message": "permission" }),
                );
            }
            "ask" => self.ask(),
            "subagent" => {
                self.run_hooks(
                    "SubagentStart",
                    json!({ "agent_id": "a1", "agent_type": "Explore" }),
                );
                self.finish("a subagent works in the background", true);
            }
            "nostop" => self.finish("ended quietly", false),
            _ => self.finish(&format!("echo: {text}"), true),
        }
        true
    }

    /// Runs the question hook; its answer arrives as [`Input::Decided`].
    fn ask(&mut self) {
        let event = self
            .event(
                "PermissionRequest",
                json!({ "tool_name": "AskUserQuestion", "tool_input": questions() }),
            )
            .to_string();
        show("\r\n● Asking a question…");
        let command = self.commands("PermissionRequest", Some("AskUserQuestion"));
        let Some(mut hook) = command.first().and_then(|command| hook_command(command)) else {
            self.finish("no question hook", true);
            return;
        };
        let Ok(mut child) = hook.spawn() else {
            self.finish("the question hook did not start", true);
            return;
        };
        if let Some(mut input) = child.stdin.take() {
            let _ = input.write_all(event.as_bytes());
        }
        if let Some(mut output) = child.stdout.take() {
            let events = self.events.clone();
            thread::spawn(move || {
                let mut printed = String::new();
                let _ = output.read_to_string(&mut printed);
                let _ = events.send(Input::Decided(printed));
            });
        }
        self.mode = Mode::Question(child);
    }

    fn decided(&mut self, printed: &str) {
        let Mode::Question(child) = &mut self.mode else {
            return;
        };
        let _ = child.wait();
        let reply: Value = serde_json::from_str(printed).unwrap_or(Value::Null);
        let decision = &reply["hookSpecificOutput"]["decision"];
        let text = match decision["behavior"].as_str() {
            Some("allow") => {
                let answers = decision["updatedInput"]["answers"]
                    .as_object()
                    .map(|answers| {
                        answers
                            .values()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                format!("answered: {answers}")
            }
            Some("deny") => "the question was declined".to_string(),
            // Claude Code would show its own dialog.
            _ => {
                show("\r\nAnswer in the terminal. Esc to cancel");
                return;
            }
        };
        self.mode = Mode::Working;
        self.run_hooks("PostToolUse", json!({ "tool_name": "AskUserQuestion" }));
        self.finish(&text, true);
    }

    /// Esc: an interrupted turn runs no Stop hook.
    fn interrupt(&mut self) {
        match std::mem::take(&mut self.mode) {
            Mode::Idle => return,
            Mode::Trust => std::process::exit(1),
            Mode::Question(mut child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            Mode::Working | Mode::Approval => {}
        }
        self.record_user(json!([{ "type": "text", "text": "[Request interrupted by user]" }]));
        show("\r\n⎿ Interrupted");
        self.prompt();
    }

    fn key(&mut self, key: Key) -> bool {
        match key {
            Key::Escape => self.interrupt(),
            Key::Redraw => {
                if let Some((cols, rows)) = console::size() {
                    show(&format!("\r\nsize: {cols}x{rows}"));
                }
            }
            Key::Paste(text) => {
                show(&text.replace('\n', "\r\n"));
                self.line.push_str(&text);
            }
            Key::Enter => match self.mode {
                Mode::Trust => {
                    self.mode = Mode::Idle;
                    self.session_start();
                }
                Mode::Idle => {
                    let text = std::mem::take(&mut self.line);
                    return self.submit(text);
                }
                _ => {}
            },
            Key::Text(text) => match self.mode {
                Mode::Approval if text == "1" => {
                    self.mode = Mode::Working;
                    self.run_hooks("PostToolUse", json!({ "tool_name": "Bash" }));
                    self.finish("approved", true);
                }
                Mode::Approval if text == "2" => {
                    self.mode = Mode::Working;
                    self.finish("denied", true);
                }
                Mode::Idle => {
                    show(&text);
                    self.line.push_str(&text);
                }
                _ => {}
            },
        }
        true
    }

    fn session_start(&mut self) {
        let model = self.flags.model.clone().unwrap_or("claude-fake".into());
        self.run_hooks(
            "SessionStart",
            json!({ "model": model, "source": "startup" }),
        );
        self.prompt();
        if let Some(prompt) = self.flags.prompt.take() {
            show(&prompt);
            self.submit(prompt);
        }
    }

    fn follow(&mut self, inputs: Receiver<Input>) -> i32 {
        let mut buffer = String::new();
        for input in inputs {
            match input {
                Input::Typed(text) => {
                    buffer.push_str(&text);
                    for key in keys(&mut buffer) {
                        if !self.key(key) {
                            self.run_hooks("SessionEnd", json!({}));
                            show("\r\nbye\r\n");
                            return 0;
                        }
                    }
                }
                Input::Decided(printed) => self.decided(&printed),
                Input::Closed => break,
            }
        }
        0
    }
}

pub(super) fn run(flags: Flags) -> i32 {
    console::prepare();
    let hooks = flags
        .settings
        .as_ref()
        .and_then(|file| File::open(file).ok())
        .and_then(|file| serde_json::from_reader::<_, Value>(file).ok())
        .map(|mut settings| settings["hooks"].take())
        .unwrap_or(Value::Null);
    let transcript = std::env::var_os("CLAUDE_CONFIG_DIR").map(|home| {
        let cwd = std::env::current_dir().unwrap_or_default();
        PathBuf::from(home)
            .join("projects")
            .join(project_folder(&cwd))
            .join(format!("{}.jsonl", flags.session))
    });
    let (events, inputs) = channel();
    let typed = events.clone();
    thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buffer = [0u8; 4096];
        let mut rest = Vec::new();
        while let Ok(count @ 1..) = stdin.read(&mut buffer) {
            rest.extend_from_slice(&buffer[..count]);
            let complete = match std::str::from_utf8(&rest) {
                Ok(text) => text.len(),
                Err(error) => error.valid_up_to(),
            };
            let text = String::from_utf8_lossy(&rest[..complete]).into_owned();
            rest.drain(..complete);
            if typed.send(Input::Typed(text)).is_err() {
                return;
            }
        }
        let _ = typed.send(Input::Closed);
    });
    show("\x1b[?2004h\x1b]0;✳ Claude Code\x07");
    show(&format!(
        "Fake Claude Code\r\nsession: {}\r\nmode: {}\r\nmodel: {}\r\n",
        flags.session,
        if flags.resumed { "resumed" } else { "new" },
        flags.model.as_deref().unwrap_or("default"),
    ));
    let trust = std::env::var_os(TRUST_ENV).is_some();
    let mut terminal = Terminal {
        flags,
        transcript,
        hooks,
        mode: Mode::Idle,
        line: String::new(),
        events,
        replies: 0,
    };
    if trust {
        terminal.mode = Mode::Trust;
        show(
            "Quick safety check: Is this a project you trust?\r\n ❯ 1. Yes, I trust this folder\r\n   2. No, exit\r\n",
        );
    } else {
        terminal.session_start();
    }
    terminal.follow(inputs)
}

#[cfg(windows)]
mod console {
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
        ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        GetConsoleMode, GetConsoleScreenBufferInfo, GetStdHandle, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetConsoleMode,
    };

    /// Raw input as VT sequences, and VT output, as Claude Code sets them.
    pub(super) fn prepare() {
        // SAFETY: plain calls on the process's own console handles; a handle
        // that is not a console makes them fail without effect.
        unsafe {
            let input = GetStdHandle(STD_INPUT_HANDLE);
            let mut mode = 0;
            if GetConsoleMode(input, &mut mode) != 0 {
                let cooked = ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT;
                SetConsoleMode(input, (mode & !cooked) | ENABLE_VIRTUAL_TERMINAL_INPUT);
            }
            let output = GetStdHandle(STD_OUTPUT_HANDLE);
            if GetConsoleMode(output, &mut mode) != 0 {
                let vt = ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
                SetConsoleMode(output, mode | vt);
            }
        }
    }

    pub(super) fn size() -> Option<(i32, i32)> {
        // SAFETY: the structure is plain data the call fills.
        unsafe {
            let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
            if GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) == 0 {
                return None;
            }
            let window = info.srWindow;
            Some((
                i32::from(window.Right - window.Left) + 1,
                i32::from(window.Bottom - window.Top) + 1,
            ))
        }
    }
}

#[cfg(not(windows))]
mod console {
    pub(super) fn prepare() {}

    pub(super) fn size() -> Option<(i32, i32)> {
        None
    }
}
