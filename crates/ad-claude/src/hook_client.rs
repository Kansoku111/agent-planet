//! What the hooks run: the server's own executable with a subcommand (the old
//! server/claude-hook.js, claude-question-hook.js and
//! subagent-effort-hook.js). Run any other way, without the `AGENT_DESK_*`
//! variables a task gets, they do nothing.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use crate::EFFORTS;
use crate::hooks::{EFFORT_COMMAND, HOOK_COMMAND, QUESTION_COMMAND};

pub const HOOK_URL_ENV: &str = "AGENT_DESK_TERMINAL_HOOK";
pub const ID_ENV: &str = "AGENT_DESK_TERMINAL_ID";
pub const SECRET_ENV: &str = "AGENT_DESK_TERMINAL_SECRET";
pub const SUBAGENT_EFFORT_ENV: &str = "AGENT_DESK_SUBAGENT_EFFORT";

/// The server's path for reports; questions go to the one beside it.
pub const HOOK_PATH: &str = "/api/terminal-hook";
pub const QUESTION_PATH: &str = "/api/terminal-question";

/// What each report a team hands its leader starts with, followed by `#` and the report's
/// mark (8 hex digits).
pub const TEAM_PREFIX: &str = "[Agent Desk チーム]";

/// The marks of the team's reports in a prompt: how a team knows its leader took one, even
/// when Claude Code took it long after it was typed.
static TEAM_MARK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"{} #([0-9a-f]{{8}})", regex::escape(TEAM_PREFIX)))
        .expect("a fixed pattern")
});
/// The run IDs heading the prompts that ask a task preset's parent for its brief.
static PRESET_MARK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[Agent Desk: (?:子に委託|独立レビュー|引き継ぎ) / ([a-f0-9-]{36})\]")
        .expect("a fixed pattern")
});

/// A team's child reports with the reply its turn ended with; it is cut to
/// stay under the server's size limit.
const MESSAGE_MAX: usize = 60_000;
const REPORT_TIMEOUT: Duration = Duration::from_secs(5);
/// Larger than any reply the server sends.
const REPLY_MAX: u64 = 1024 * 1024;

/// One hook: what it is told, how it reads variables, and what it prints.
type Hook = fn(Value, &dyn Fn(&str) -> Option<String>) -> Option<Value>;

/// Runs `command` if it names a hook, with the process's own input, output and
/// environment. `false` when it is not a hook.
pub fn run(command: &str) -> bool {
    run_with(
        command,
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
        &|name| std::env::var(name).ok(),
    )
}

/// A hook never fails Claude Code: on any problem it prints nothing, which
/// leaves the matter to Claude Code itself.
pub fn run_with(
    command: &str,
    input: &mut dyn Read,
    output: &mut dyn Write,
    env: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let work: Hook = match command {
        HOOK_COMMAND => forward,
        QUESTION_COMMAND => ask,
        EFFORT_COMMAND => effort,
        _ => return false,
    };
    let mut raw = Vec::new();
    if input.read_to_end(&mut raw).is_ok()
        && let Ok(event) = serde_json::from_slice::<Value>(&raw)
        && let Some(reply) = work(event, env)
    {
        let _ = output.write_all(reply.to_string().as_bytes());
        let _ = output.flush();
    }
    true
}

struct Target {
    port: u16,
    id: String,
    secret: String,
}

/// Where to report: only to the loopback address the task was given.
fn target(env: &dyn Fn(&str) -> Option<String>) -> Option<Target> {
    let url = env(HOOK_URL_ENV)?;
    let rest = url.strip_prefix("http://127.0.0.1:")?;
    let (port, path) = rest.split_once('/')?;
    if format!("/{path}") != HOOK_PATH {
        return None;
    }
    let id = env(ID_ENV).filter(|id| !id.is_empty())?;
    let secret = env(SECRET_ENV).filter(|secret| !secret.is_empty())?;
    Some(Target {
        port: port.parse().ok()?,
        id,
        secret,
    })
}

/// What a report keeps: the prompt and the tool's input and output are not
/// needed and can be large.
fn report_of(mut event: Value) -> Value {
    if let Some(fields) = event.as_object_mut() {
        // Teams and task presets need to know which of their messages a prompt carries.
        if fields.get("hook_event_name").and_then(Value::as_str) == Some("UserPromptSubmit")
            && let Some(prompt) = fields.get("prompt").and_then(Value::as_str)
        {
            let marks = |pattern: &Regex| -> Vec<Value> {
                pattern
                    .captures_iter(prompt)
                    .map(|found| found[1].into())
                    .collect()
            };
            let (team, presets) = (marks(&TEAM_MARK), marks(&PRESET_MARK));
            // Local commands aren't a first message to the model. Don't exclude
            // slash skills, which can carry the user's actual request.
            if matches!(
                prompt.split_whitespace().next(),
                None | Some(
                    "/model" | "/effort" | "/clear" | "/help" | "/status" | "/exit" | "/quit"
                )
            ) {
                fields.insert("local_command".into(), true.into());
            }
            fields.insert("team_marks".into(), team.into());
            fields.insert("task_preset_marks".into(), presets.into());
        }
        fields.remove("prompt");
        fields.remove("tool_input");
        fields.remove("tool_response");
        if let Some(Value::String(message)) = fields.get_mut("last_assistant_message")
            && let Some((end, _)) = message.char_indices().nth(MESSAGE_MAX)
        {
            message.truncate(end);
            message.push_str("\n…");
        }
    }
    event
}

fn forward(event: Value, env: &dyn Fn(&str) -> Option<String>) -> Option<Value> {
    let target = target(env)?;
    let body = json!({ "id": target.id, "secret": target.secret, "event": report_of(event) });
    let (status, reply) = post(target.port, HOOK_PATH, &body, Some(REPORT_TIMEOUT)).ok()?;
    if status != 200 {
        return None;
    }
    let reply: Value = serde_json::from_slice(&reply).ok()?;
    let output = match body["event"]["hook_event_name"].as_str()? {
        "UserPromptSubmit" => {
            json!({"hookEventName":"UserPromptSubmit", "additionalContext":reply["context"].as_str()?})
        }
        "PreToolUse" if reply["deny"] == true => {
            json!({"hookEventName":"PreToolUse", "permissionDecision":"deny", "permissionDecisionReason":"引き継ぎ文の作成中はツールを使わず、文章だけを返してください。"})
        }
        _ => return None,
    };
    Some(json!({"hookSpecificOutput":output}))
}

/// Hands AskUserQuestion's questions to the server and waits until they are
/// answered (or dismissed) in the chat view. No time limit: Claude Code ends
/// this process when they are answered in its own dialog.
fn ask(event: Value, env: &dyn Fn(&str) -> Option<String>) -> Option<Value> {
    let target = target(env)?;
    if event["hook_event_name"] != "PermissionRequest" || event["tool_name"] != "AskUserQuestion" {
        return None;
    }
    let body = json!({ "id": target.id, "secret": target.secret, "input": event["tool_input"] });
    let (status, reply) = post(target.port, QUESTION_PATH, &body, None).ok()?;
    if status != 200 {
        return None;
    }
    let reply: Value = serde_json::from_slice(&reply).ok()?;
    let decision = &reply["decision"];
    matches!(decision["behavior"].as_str(), Some("allow" | "deny")).then(|| {
        json!({ "hookSpecificOutput": { "hookEventName": "PermissionRequest", "decision": decision } })
    })
}

/// Gives every subagent the reasoning level chosen for Claude Code's own
/// subagents. A subagent on another model than the task does not inherit the
/// task's level, and the Agent tool takes one per call.
fn effort(event: Value, env: &dyn Fn(&str) -> Option<String>) -> Option<Value> {
    let level = env(SUBAGENT_EFFORT_ENV).filter(|level| EFFORTS.contains(&level.as_str()))?;
    let mut input = event.get("tool_input")?.as_object()?.clone();
    input.insert("effort".into(), level.into());
    Some(json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "updatedInput": input } }))
}

/// A POST to the loopback server. Plain HTTP over one connection is all it
/// needs, and keeps the hook small and quick to start.
fn post(
    port: u16,
    path: &str,
    body: &Value,
    timeout: Option<Duration>,
) -> io::Result<(u16, Vec<u8>)> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, REPORT_TIMEOUT)?;
    stream.set_write_timeout(Some(REPORT_TIMEOUT))?;
    stream.set_read_timeout(timeout)?;
    let body = serde_json::to_vec(body)?;
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()?;
    let mut reply = Vec::new();
    stream.take(REPLY_MAX).read_to_end(&mut reply)?;
    parse_reply(&reply).ok_or_else(|| io::Error::other("not an HTTP reply"))
}

fn parse_reply(reply: &[u8]) -> Option<(u16, Vec<u8>)> {
    let end = reply.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&reply[..end])
        .ok()?
        .to_ascii_lowercase();
    let status = head.split_whitespace().nth(1)?.parse().ok()?;
    let body = &reply[end + 4..];
    let chunked = head
        .lines()
        .any(|line| line.starts_with("transfer-encoding:") && line.contains("chunked"));
    Some((
        status,
        if chunked {
            dechunk(body)?
        } else {
            body.to_vec()
        },
    ))
}

fn dechunk(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut whole = Vec::new();
    loop {
        let end = body.windows(2).position(|window| window == b"\r\n")?;
        let size = std::str::from_utf8(&body[..end]).ok()?;
        let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
        if size == 0 {
            return Some(whole);
        }
        let start = end + 2;
        whole.extend_from_slice(body.get(start..start.checked_add(size)?)?);
        body = body.get(start + size + 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    /// One request in, the given reply out; returns the request.
    fn server(reply: &'static str) -> (u16, thread::JoinHandle<(String, Value)>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            let (head, body) = loop {
                let count = stream.read(&mut buffer).unwrap();
                assert!(count > 0, "the request ended early");
                request.extend_from_slice(&buffer[..count]);
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8(request[..end].to_vec()).unwrap();
                    let length: usize = head
                        .lines()
                        .find_map(|line| line.strip_prefix("Content-Length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    if request.len() >= end + 4 + length {
                        break (head, request[end + 4..].to_vec());
                    }
                }
            };
            stream.write_all(reply.as_bytes()).unwrap();
            (head, serde_json::from_slice(&body).unwrap())
        });
        (port, handle)
    }

    fn env_for(port: u16) -> impl Fn(&str) -> Option<String> {
        move |name| match name {
            HOOK_URL_ENV => Some(format!("http://127.0.0.1:{port}{HOOK_PATH}")),
            ID_ENV => Some("task-1".into()),
            SECRET_ENV => Some("secret".into()),
            SUBAGENT_EFFORT_ENV => Some("low".into()),
            _ => None,
        }
    }

    fn call(command: &str, input: &Value, env: &dyn Fn(&str) -> Option<String>) -> String {
        let mut output = Vec::new();
        assert!(run_with(
            command,
            &mut input.to_string().as_bytes(),
            &mut output,
            env
        ));
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn a_report_leaves_out_the_prompt_and_cuts_a_long_reply() {
        let (port, request) = server("HTTP/1.1 204 No Content\r\n\r\n");
        let event = json!({ "hook_event_name": "Stop", "prompt": "private", "tool_input": { "a": 1 },
            "tool_response": "big", "last_assistant_message": "あ".repeat(MESSAGE_MAX + 5) });
        assert_eq!(call(HOOK_COMMAND, &event, &env_for(port)), "");
        let (head, body) = request.join().unwrap();
        assert!(head.starts_with("POST /api/terminal-hook HTTP/1.1\r\n"));
        assert!(head.contains(&format!("Host: 127.0.0.1:{port}")));
        assert_eq!(body["id"], "task-1");
        assert_eq!(body["secret"], "secret");
        let sent = body["event"].as_object().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent["last_assistant_message"].as_str().unwrap(),
            format!("{}\n…", "あ".repeat(MESSAGE_MAX))
        );
    }

    #[test]
    fn a_prompts_marks_name_the_messages_it_carries() {
        let run = "0e9c1d2a-1111-4222-8333-abcdef012345";
        let prompt = format!(
            "[Agent Desk チーム] 2 件がまとめて届きました。\n[Agent Desk チーム] #abcdef01 子\n\
             [Agent Desk チーム] #0123456789 子\n[Agent Desk チーム] #xyz\n\
             [Agent Desk: 子に委託 / {run}]\n[Agent Desk: 独立レビュー / {run}]\n\
             [Agent Desk: 子に委託の結果 / {run}]"
        );
        let report = report_of(json!({ "hook_event_name": "UserPromptSubmit", "prompt": prompt }));
        // The first eight digits count, as in the old app.
        assert_eq!(report["team_marks"], json!(["abcdef01", "01234567"]));
        assert_eq!(report["task_preset_marks"], json!([run, run]));
        let plain = report_of(json!({ "hook_event_name": "UserPromptSubmit", "prompt": "hi" }));
        assert_eq!(plain["team_marks"], json!([]));
        assert_eq!(plain["task_preset_marks"], json!([]));
        for prompt in [" ", "/model opus", "/help"] {
            let report =
                report_of(json!({ "hook_event_name": "UserPromptSubmit", "prompt": prompt }));
            assert_eq!(report["local_command"], true);
            assert!(report.get("prompt").is_none());
        }
    }

    #[test]
    fn a_question_waits_for_the_decision() {
        let (port, request) = server(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n\
             1b\r\n{\"decision\":{\"behavior\":\"al\r\n6\r\nlow\"}}\r\n0\r\n\r\n",
        );
        let event = json!({ "hook_event_name": "PermissionRequest", "tool_name": "AskUserQuestion",
            "tool_input": { "questions": [] } });
        let reply: Value =
            serde_json::from_str(&call(QUESTION_COMMAND, &event, &env_for(port))).unwrap();
        assert_eq!(
            reply,
            json!({ "hookSpecificOutput": { "hookEventName": "PermissionRequest",
                "decision": { "behavior": "allow" } } })
        );
        let (head, body) = request.join().unwrap();
        assert!(head.starts_with("POST /api/terminal-question "));
        assert_eq!(body["input"], json!({ "questions": [] }));

        for reply in [
            "HTTP/1.1 204 No Content\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 29\r\n\r\n{\"decision\":{\"behavior\":\"?\"}}",
        ] {
            let (port, request) = server(reply);
            assert_eq!(call(QUESTION_COMMAND, &event, &env_for(port)), "");
            request.join().unwrap();
        }
    }

    #[test]
    fn nothing_happens_without_a_task_or_for_other_tools() {
        let event = json!({ "hook_event_name": "PermissionRequest", "tool_name": "Bash" });
        // Nothing listens: a request would be seen as a refused connection, not a hang.
        assert_eq!(call(QUESTION_COMMAND, &event, &env_for(1)), "");
        let elsewhere = |name: &str| {
            (name == HOOK_URL_ENV)
                .then(|| "http://example.com:80/api/terminal-hook".to_string())
                .or_else(|| env_for(1)(name).filter(|_| name != HOOK_URL_ENV))
        };
        assert!(target(&elsewhere).is_none());
        assert!(target(&|_| None).is_none());
        assert!(!run_with(
            "serve",
            &mut io::empty(),
            &mut Vec::new(),
            &env_for(1)
        ));
    }

    #[test]
    fn the_effort_hook_adds_the_level_to_the_agent_call() {
        let event =
            json!({ "tool_name": "Agent", "tool_input": { "prompt": "p", "effort": "max" } });
        let reply: Value =
            serde_json::from_str(&call(EFFORT_COMMAND, &event, &env_for(1))).unwrap();
        assert_eq!(
            reply["hookSpecificOutput"]["updatedInput"],
            json!({ "prompt": "p", "effort": "low" })
        );
        assert_eq!(call(EFFORT_COMMAND, &event, &|_| None), "");
        assert_eq!(call(EFFORT_COMMAND, &json!({}), &env_for(1)), "");
    }
}
