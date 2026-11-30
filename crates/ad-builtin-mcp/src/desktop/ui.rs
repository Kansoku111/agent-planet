//! The UI-element tools (the old desktop-ui.js), through the agent-desktop CLI
//! (https://github.com/vercel-labs/agent-desktop, Apache-2.0, the npm package of the same
//! name). It reads an app's UI elements through UI Automation and operates them by name
//! and role, so an action survives window moves and DPI scaling and needs no screenshot.
//! Apps that expose little accessibility information still need the pixel tools.
//!
//! The CLI prints one JSON envelope per call (`{ ok, data | error }`). It is passed to
//! the agent as it is: its error `suggestion` and `disposition` (whether a retry is safe)
//! are what the agent needs to recover.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, ensure};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::ToolDef;

const TIMEOUT: Duration = Duration::from_secs(60);
/// A whole-window snapshot of a browser can run to megabytes; the agent narrows it with
/// skeleton, root or find.
const MAX_OUTPUT_CHARS: usize = 40_000;

const ACTIONS: [&str; 16] = [
    "click",
    "double-click",
    "triple-click",
    "right-click",
    "type",
    "set-value",
    "clear",
    "focus",
    "select",
    "toggle",
    "check",
    "uncheck",
    "expand",
    "collapse",
    "scroll",
    "scroll-to",
];
/// Actions that also take a value.
const TEXT_ACTIONS: [&str; 3] = ["type", "set-value", "select"];

/// The CLI inside the installed package. It is run directly, not through the package's
/// Node launcher: that saves a Node start per call, and npm may skip the install script
/// that would link the launcher to the binary. `None` on other systems, other CPUs or
/// without the package.
pub fn find_binary() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let name = match std::env::consts::ARCH {
        "x86_64" => "agent-desktop-win32-x64.exe",
        "aarch64" => "agent-desktop-win32-arm64.exe",
        _ => return None,
    };
    crate::external::package_file(
        "AGENT_PLANET_AGENT_DESKTOP",
        &format!("agent-desktop/bin/{name}"),
    )
}

/// How the CLI is run.
#[derive(Clone, Debug)]
pub struct UiCommand {
    pub program: PathBuf,
    /// Arguments before the command's own (a script, in tests).
    pub prefix: Vec<OsString>,
    /// Where the CLI keeps its UI snapshots, which hold on-screen text: Agent Planet's own
    /// folder, not the user's home. Never created here: the CLI makes it owner-only and
    /// refuses one whose permissions it did not set.
    pub state: Option<PathBuf>,
    pub cwd: PathBuf,
}

// ---------------------------------------------------------------- command lines

fn text<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args[key].as_str().filter(|value| !value.is_empty())
}

/// String options use `--name=value` and positionals follow `--`, so a value that starts
/// with "-" (text to type, a name to search) is never read as another option.
fn option(argv: &mut Vec<String>, name: &str, value: Option<impl std::fmt::Display>) {
    if let Some(value) = value {
        argv.push(format!("--{name}={value}"));
    }
}

fn integer(args: &Value, key: &str, min: i64, max: i64) -> anyhow::Result<Option<i64>> {
    match &args[key] {
        Value::Null => Ok(None),
        value => {
            let number = value.as_i64().filter(|number| (min..=max).contains(number));
            ensure!(
                number.is_some(),
                "{key} は {min}〜{max} の整数で指定してください"
            );
            Ok(number)
        }
    }
}

fn qualified_ref(value: &Value) -> anyhow::Result<&str> {
    let part = |text: &str| {
        !text.is_empty()
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    };
    let given = value.as_str().filter(|text| {
        text.strip_prefix('@')
            .and_then(|rest| rest.split_once(":e"))
            .is_some_and(|(snapshot, element)| {
                part(snapshot) && !element.is_empty() && element.bytes().all(|b| b.is_ascii_digit())
            })
    });
    match given {
        Some(text) => Ok(text),
        None => bail!(
            "ref は ui_snapshot / ui_find が返した \"@<snapshot_id>:eN\" の形で指定してください（\"@e3\" のような短縮形は使えません）"
        ),
    }
}

/// Options that choose the window or region to read; shared by ui_snapshot and ui_find.
fn scope(argv: &mut Vec<String>, args: &Value) -> anyhow::Result<()> {
    option(argv, "app", text(args, "app"));
    option(argv, "window-id", text(args, "window_id"));
    option(argv, "surface", text(args, "surface"));
    if !args["root"].is_null() {
        option(argv, "root", Some(qualified_ref(&args["root"])?));
    }
    option(
        argv,
        "timeout-ms",
        integer(args, "timeout_ms", 100, 60_000)?,
    );
    Ok(())
}

fn list_args(args: &Value) -> anyhow::Result<Vec<String>> {
    match args["kind"].as_str() {
        Some("apps") => {
            let mut argv = vec!["list-apps".to_string()];
            option(&mut argv, "app", text(args, "app"));
            Ok(argv)
        }
        // list-windows matches the app name exactly, so a guessed "Calculator" (the
        // window says CalculatorApp.exe) finds nothing and the agent gives up; windows
        // are always listed in full instead.
        Some("windows") => Ok(vec!["list-windows".to_string()]),
        _ => bail!("kind は \"apps\" か \"windows\" を指定してください"),
    }
}

fn snapshot_args(args: &Value) -> anyhow::Result<Vec<String>> {
    let mut argv = vec!["snapshot".to_string()];
    scope(&mut argv, args)?;
    // Interactive elements only and compact are the defaults: a full tree is mostly text
    // nobody can act on.
    if args["interactive_only"] != Value::Bool(false) {
        argv.push("--interactive-only".into());
    }
    if args["compact"] != Value::Bool(false) {
        argv.push("--compact".into());
    }
    if args["skeleton"] == Value::Bool(true) {
        argv.push("--skeleton".into());
    }
    option(&mut argv, "max-depth", integer(args, "max_depth", 1, 30)?);
    Ok(argv)
}

fn find_args(args: &Value) -> anyhow::Result<Vec<String>> {
    let mut argv = vec!["find".to_string()];
    scope(&mut argv, args)?;
    for key in ["role", "name", "text", "value"] {
        option(&mut argv, key, text(args, key));
    }
    if args["exact"] == Value::Bool(true) {
        argv.push("--exact".into());
    }
    // The CLI returns up to 50 matches; a smaller default keeps the answer short.
    let limit = integer(args, "limit", 1, 200)?.unwrap_or(20);
    option(&mut argv, "limit", Some(limit));
    Ok(argv)
}

fn act_args(args: &Value) -> anyhow::Result<Vec<String>> {
    let Some(action) = args["action"]
        .as_str()
        .filter(|action| ACTIONS.contains(action))
    else {
        bail!(
            "action は {} のいずれかを指定してください",
            ACTIONS.join(", ")
        );
    };
    let reference = qualified_ref(&args["ref"])?;
    let mut argv = vec![action.to_string()];
    // Physical input only when the agent asks for it.
    if args["headed"] == Value::Bool(true) {
        argv.push("--headed".into());
    }
    if action == "scroll" {
        option(&mut argv, "direction", text(args, "direction"));
        option(&mut argv, "amount", integer(args, "amount", 1, 100)?);
    }
    argv.push("--".into());
    argv.push(reference.to_string());
    if TEXT_ACTIONS.contains(&action) {
        let Some(value) = args["text"].as_str() else {
            bail!("{action} には text を指定してください");
        };
        argv.push(value.to_string());
    }
    Ok(argv)
}

/// The command line of one `ui_*` tool.
pub(crate) fn command_line(tool: &str, args: &Value) -> anyhow::Result<Vec<String>> {
    match tool {
        "ui_list" => list_args(args),
        "ui_snapshot" => snapshot_args(args),
        "ui_find" => find_args(args),
        "ui_act" => act_args(args),
        other => bail!("Unknown tool: {other}"),
    }
}

// ---------------------------------------------------------------- running the CLI

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_OUTPUT_CHARS) {
        None => text.to_string(),
        Some((cut, _)) => format!(
            "{}\n…（出力が長いため {MAX_OUTPUT_CHARS} 文字で切り詰めました。skeleton や root、ui_find で範囲を絞ってください）",
            &text[..cut]
        ),
    }
}

/// Runs the CLI once: the envelope it printed, as `Ok` when the CLI reported ok.
pub(crate) async fn run(command: &UiCommand, argv: &[String]) -> Result<String, String> {
    run_within(command, argv, TIMEOUT).await
}

async fn run_within(
    command: &UiCommand,
    argv: &[String],
    timeout: Duration,
) -> Result<String, String> {
    let mut spawn = Command::new(&command.program);
    spawn
        .args(&command.prefix)
        .args(argv)
        .current_dir(&command.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(state) = &command.state {
        spawn.env("AGENT_DESKTOP_HOME", state);
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        spawn.creation_flags(CREATE_NO_WINDOW);
    }
    // Windows refuses to start the unsigned binary (Smart App Control, antivirus) before
    // it can print anything.
    let child = spawn.spawn().map_err(|error| {
        format!(
            "agent-desktop を起動できませんでした。Smart App Control やウイルス対策ソフトが実行をブロックしている可能性があります（署名のない実行ファイルです）: {error}"
        )
    })?;
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| "agent-desktop が時間内に終わりませんでした".to_string())?
        .map_err(|error| error.to_string())?;
    let out = String::from_utf8_lossy(&output.stdout);
    let out = out.trim();
    // A failed action exits non-zero but still prints its envelope; only a missing one is
    // a crash.
    if out.is_empty() {
        return if output.status.success() {
            Ok(String::new())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(match stderr.trim() {
                "" => format!("agent-desktop が失敗しました（{}）", output.status),
                text => text.to_string(),
            })
        };
    }
    let ok = serde_json::from_str::<Value>(out).is_ok_and(|value| value["ok"] == Value::Bool(true));
    if ok { Ok(clip(out)) } else { Err(clip(out)) }
}

// ---------------------------------------------------------------- tools

fn with_target(mut properties: Value) -> Value {
    let target = json!({
        "app": { "type": "string", "description": "App name as ui_list shows it, e.g. \"Notepad.exe\". Store apps are listed as ApplicationFrameHost.exe in kind=apps; use the app_name of their window from kind=windows (e.g. \"CalculatorApp.exe\"). Not needed for a shell surface such as the taskbar." },
        "window_id": { "type": "string", "description": "Window id from ui_list kind=windows (e.g. \"w-4521\"), when the app has several windows." },
        "surface": {
            "type": "string",
            "enum": ["window", "focused", "sheet", "menu", "taskbar", "system-tray", "system-tray-overflow", "start-menu", "action-center"],
            "description": "What to read instead of the app window: an open menu, a dialog (sheet), or a shell surface such as the taskbar. Default window."
        },
        "root": { "type": "string", "description": "Read only inside this element (\"@<snapshot_id>:eN\") instead of the whole window." },
        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 60000, "description": "Read deadline (default 3000-5000). Raise it for browsers and Electron apps, which read thin until they settle." }
    });
    if let (Some(all), Some(target)) = (properties.as_object_mut(), target.as_object()) {
        let own = std::mem::take(all);
        all.extend(target.clone());
        all.extend(own);
    }
    properties
}

fn schema(properties: Value, required: &[&str]) -> Value {
    let mut schema =
        json!({ "type": "object", "properties": properties, "additionalProperties": false });
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

pub(crate) fn tools() -> Vec<ToolDef> {
    vec![
        ToolDef::new(
            "ui_list",
            "List running apps or open windows (with their ids and app_name) to find the app name for ui_snapshot / ui_find. Start here. Use kind=windows for Store apps.",
            schema(
                json!({
                    "kind": { "type": "string", "enum": ["apps", "windows"] },
                    "app": { "type": "string", "description": "A fragment of the app name, to narrow kind=apps. kind=windows always lists every window." }
                }),
                &["kind"],
            ),
        )
        .read_only(),
        ToolDef::new(
            "ui_snapshot",
            "Read an app's UI elements as JSON. Elements you can act on carry a ref (\"@<snapshot_id>:eN\") for ui_act. \
             No pixels and no mouse movement; works on windows behind others but not minimized ones (restore them first). \
             Large apps: take a skeleton first, then read one region with root. Refs belong to their snapshot; take a new one after the UI changes.",
            schema(
                with_target(json!({
                    "skeleton": { "type": "boolean", "description": "Shallow map with children_count on cut branches, to find the region to read." },
                    "interactive_only": { "type": "boolean", "description": "Only elements you can act on (default true)." },
                    "compact": { "type": "boolean", "description": "Collapse single-child unnamed nodes (default true)." },
                    "max_depth": { "type": "integer", "minimum": 1, "maximum": 30, "description": "Tree depth (default 10)." }
                })),
                &[],
            ),
        )
        .read_only(),
        ToolDef::new(
            "ui_find",
            "Search an app's UI elements by role, name, text or value and get their refs. Cheaper than a snapshot when you know what you are looking for (role e.g. button, textfield, checkbox).",
            schema(
                with_target(json!({
                    "role": { "type": "string" },
                    "name": { "type": "string", "description": "Accessible name or label." },
                    "text": { "type": "string", "description": "Text in the name, value, title or description." },
                    "value": { "type": "string", "description": "Current value." },
                    "exact": { "type": "boolean", "description": "Case-insensitive exact match for name and value instead of a substring." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Most matches to return (default 20)." }
                })),
                &[],
            ),
        )
        .read_only(),
        ToolDef::new(
            "ui_act",
            "Operate one element by ref from ui_snapshot / ui_find, through UI Automation (no mouse movement, no focus change). Returns the delivery result, not the new screen: \
             check it with ui_snapshot / ui_find / screenshot. If disposition.retry is not \"safe\" the action may have landed, so read the state before repeating it. \
             On Windows, type, right-click, double-click, triple-click and focus work only with headed=true (they move the real cursor or take the focus); prefer set-value to type text. \
             The other actions work without it.",
            schema(
                json!({
                    "action": { "type": "string", "enum": ACTIONS },
                    "ref": { "type": "string", "description": "\"@<snapshot_id>:eN\" from ui_snapshot / ui_find." },
                    "text": { "type": "string", "description": "The text for type, the value for set-value, the option to choose for select." },
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"], "description": "For scroll (default down)." },
                    "amount": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Scroll units for scroll (default 3)." },
                    "headed": { "type": "boolean", "description": "Allow physical input: moves the real cursor or takes the focus. Only for the actions that need it, when the user is not using the PC." }
                }),
                &["action", "ref"],
            ),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const REF: &str = "@s8f3k2p9:e12";

    fn line(tool: &str, args: Value) -> Vec<String> {
        command_line(tool, &args).unwrap()
    }

    fn refused(tool: &str, args: Value, needle: &str) {
        let error = command_line(tool, &args).unwrap_err().to_string();
        assert!(error.contains(needle), "{tool}: {error}");
    }

    #[test]
    fn snapshot_defaults_to_interactive_compact_and_passes_the_scope() {
        assert_eq!(
            line("ui_snapshot", json!({})),
            ["snapshot", "--interactive-only", "--compact"]
        );
        assert_eq!(
            line(
                "ui_snapshot",
                json!({ "app": "Notepad.exe", "window_id": "w-4521", "surface": "sheet", "root": REF,
                        "skeleton": true, "interactive_only": false, "compact": false, "max_depth": 3, "timeout_ms": 8000 })
            ),
            [
                "snapshot",
                "--app=Notepad.exe",
                "--window-id=w-4521",
                "--surface=sheet",
                "--root=@s8f3k2p9:e12",
                "--timeout-ms=8000",
                "--skeleton",
                "--max-depth=3"
            ]
        );
    }

    #[test]
    fn refs_must_be_qualified_and_numbers_in_range() {
        for root in ["@e3", "e3", "@:e1", "@a:e", "@a:ex", "@a b:e1"] {
            refused("ui_snapshot", json!({ "root": root }), "@<snapshot_id>:eN");
        }
        refused("ui_act", json!({ "action": "click" }), "@<snapshot_id>:eN");
        refused("ui_snapshot", json!({ "max_depth": 0 }), "max_depth");
        refused("ui_snapshot", json!({ "timeout_ms": 1.5 }), "timeout_ms");
    }

    #[test]
    fn find_limits_matches_and_keeps_dash_values() {
        assert_eq!(
            line(
                "ui_find",
                json!({ "role": "button", "name": "保存", "exact": true })
            ),
            [
                "find",
                "--role=button",
                "--name=保存",
                "--exact",
                "--limit=20"
            ]
        );
        assert_eq!(
            line(
                "ui_find",
                json!({ "app": "calc", "text": "-5", "limit": 3 })
            ),
            ["find", "--app=calc", "--text=-5", "--limit=3"]
        );
    }

    #[test]
    fn only_apps_are_narrowed_by_name() {
        assert_eq!(line("ui_list", json!({ "kind": "apps" })), ["list-apps"]);
        assert_eq!(
            line("ui_list", json!({ "kind": "apps", "app": "note" })),
            ["list-apps", "--app=note"]
        );
        assert_eq!(
            line("ui_list", json!({ "kind": "windows", "app": "Calculator" })),
            ["list-windows"]
        );
        refused("ui_list", json!({}), "kind");
    }

    #[test]
    fn actions_put_options_before_the_separator() {
        let act = |args| line("ui_act", args);
        assert_eq!(
            act(json!({ "action": "click", "ref": REF })),
            ["click", "--", REF]
        );
        assert_eq!(
            act(json!({ "action": "set-value", "ref": REF, "text": "-abc" })),
            ["set-value", "--", REF, "-abc"]
        );
        assert_eq!(
            act(json!({ "action": "set-value", "ref": REF, "text": "" })),
            ["set-value", "--", REF, ""]
        );
        assert_eq!(
            act(json!({ "action": "type", "ref": REF, "text": "こんにちは", "headed": true })),
            ["type", "--headed", "--", REF, "こんにちは"]
        );
        assert_eq!(
            act(json!({ "action": "scroll", "ref": REF, "direction": "up", "amount": 5 })),
            ["scroll", "--direction=up", "--amount=5", "--", REF]
        );
        for action in ["click", "right-click", "focus"] {
            assert!(
                !act(json!({ "action": action, "ref": REF })).contains(&"--headed".to_string())
            );
        }
        refused(
            "ui_act",
            json!({ "action": "launch", "ref": REF }),
            "action",
        );
        refused("ui_act", json!({ "action": "type", "ref": REF }), "text");
        refused(
            "ui_act",
            json!({ "action": "select", "ref": REF, "text": 5 }),
            "text",
        );
    }

    #[test]
    fn the_tool_schemas_name_every_action() {
        let tools = tools();
        let names: Vec<_> = tools.iter().map(|tool| tool.spec.name.as_str()).collect();
        assert_eq!(names, ["ui_list", "ui_snapshot", "ui_find", "ui_act"]);
        let act = &tools[3];
        assert_eq!(
            act.spec.parameters["properties"]["action"]["enum"]
                .as_array()
                .unwrap()
                .len(),
            ACTIONS.len()
        );
        assert!(!act.read_only && tools[0].read_only);
        assert!(tools[1].spec.parameters["properties"]["app"].is_object());
        assert!(tools[1].spec.parameters["properties"]["max_depth"].is_object());
    }

    #[test]
    fn long_output_is_cut_with_a_note() {
        let long = "あ".repeat(MAX_OUTPUT_CHARS + 5);
        let cut = clip(&long);
        assert!(cut.starts_with('あ') && cut.contains("切り詰めました"));
        assert_eq!(clip("short"), "short");
    }
}
