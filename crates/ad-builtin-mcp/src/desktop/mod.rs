//! The desktop tool (Windows, the old desktop-mcp.js): see the screen and drive the mouse
//! and keyboard like a person at the PC.
//!
//! Screenshots are scaled to fit 1280x800; every coordinate the agent sends is a pixel of
//! the latest screenshot of the current display, mapped back to physical pixels here.
//! The `ui_*` tools ([`ui`]) work on UI elements instead of pixels.

mod helper;
mod screen;
pub mod ui;

use std::path::Path;
use std::time::Duration;

use ad_core::{ContentBlock, ToolOutput};
use anyhow::{Context as _, anyhow, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::{CallContext, ToolDef, ToolServer};

pub use helper::HelperCommand;
use helper::{Helper, HelperError};
use screen::{Display, Key, Rect, display_for, parse_keys, to_screen, to_view, view_for};
pub use ui::UiCommand;

const PIXEL_INSTRUCTIONS: &str = "Controls the user's real Windows desktop with mouse and keyboard. Take a screenshot first and after anything \
that changes the screen; coordinates are pixels of the latest screenshot. Prefer shell or file tools when they can do the job, \
and use this for apps that have no other interface. The user may be using the PC at the same time: do only what the task needs, \
and ask before anything irreversible (sending, purchasing, deleting, changing system settings).";
const UI_INSTRUCTIONS: &str = " Where an app exposes its UI elements, prefer ui_snapshot / ui_find / ui_act over clicking pixels: they act on elements by name \
without moving the mouse. Use the screenshot tools for apps whose elements come back empty or unnamed, and to confirm the result.";

/// One top-level window, as the helper lists them.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Window {
    handle: i64,
    title: String,
    process: String,
    minimized: bool,
    focused: bool,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl Window {
    fn rect(&self) -> Rect {
        Rect {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

struct State {
    command: HelperCommand,
    helper: Option<Helper>,
    /// Which display the agent is looking at; its screenshots define the coordinates.
    current_display: usize,
}

impl State {
    async fn call(&mut self, cmd: &str, args: Value) -> anyhow::Result<Value> {
        if self.helper.is_none() {
            self.helper = Some(Helper::start(&self.command).await.map_err(message)?);
        }
        let helper = self.helper.as_mut().context("the helper is gone")?;
        match helper.call(cmd, args).await {
            Ok(result) => Ok(result),
            Err(error) => {
                if matches!(error, HelperError::Broken(_)) {
                    self.helper = None;
                }
                Err(message(error))
            }
        }
    }

    async fn items<T: for<'de> Deserialize<'de>>(&mut self, cmd: &str) -> anyhow::Result<Vec<T>> {
        let mut result = self.call(cmd, json!({})).await?;
        Ok(serde_json::from_value(result["items"].take())?)
    }

    async fn displays(&mut self) -> anyhow::Result<Vec<Display>> {
        let displays: Vec<Display> = self.items("displays").await?;
        if displays.is_empty() {
            bail!("ディスプレイが見つかりません");
        }
        Ok(displays)
    }

    fn pick(&self, displays: &[Display]) -> Display {
        displays
            .get(self.current_display)
            .or_else(|| displays.first())
            .cloned()
            .unwrap_or_default()
    }

    async fn active_display(&mut self) -> anyhow::Result<Display> {
        let displays = self.displays().await?;
        Ok(self.pick(&displays))
    }

    async fn capture(
        &mut self,
        area: Rect,
        cursor: bool,
        quality: u32,
    ) -> anyhow::Result<ContentBlock> {
        let (width, height) = view_for(area.width, area.height);
        let mut result = self
            .call(
                "capture",
                json!({ "x": area.x, "y": area.y, "width": area.width, "height": area.height,
                        "outWidth": width, "outHeight": height, "cursor": cursor, "quality": quality }),
            )
            .await?;
        match result["data"].take() {
            Value::String(data) => Ok(ContentBlock::Image {
                media_type: "image/jpeg".into(),
                data,
            }),
            _ => bail!("スクリーンショットを撮れませんでした"),
        }
    }

    async fn screenshot(&mut self, display: &Display) -> anyhow::Result<ContentBlock> {
        let area = Rect {
            x: display.x,
            y: display.y,
            width: display.width,
            height: display.height,
        };
        self.capture(area, true, 70).await
    }

    /// An action's result: a short note plus, unless turned off, a fresh screenshot.
    async fn after_action(
        &mut self,
        note: String,
        args: &Value,
        display: &Display,
        context: &CallContext,
    ) -> anyhow::Result<Vec<ContentBlock>> {
        if args["screenshot"] == Value::Bool(false) {
            return Ok(vec![ContentBlock::text(note)]);
        }
        let settle = args["settle_ms"]
            .as_f64()
            .unwrap_or(500.0)
            .clamp(0.0, 5000.0);
        pause(Duration::from_millis(settle as u64), context).await?;
        Ok(vec![
            ContentBlock::text(note),
            self.screenshot(display).await?,
        ])
    }

    /// Virtual-key codes for a parsed combination; characters whose key depends on the
    /// keyboard layout are asked of the helper.
    async fn resolve(&mut self, combo: &[Key]) -> anyhow::Result<Vec<u16>> {
        let mut keys = Vec::new();
        for key in combo {
            match *key {
                Key::Code(code) => keys.push(code),
                Key::Char(c) => {
                    let found = self
                        .call("keyForChar", json!({ "char": c.to_string() }))
                        .await?;
                    let code = found["vk"]
                        .as_u64()
                        .and_then(|code| u16::try_from(code).ok())
                        .ok_or_else(|| anyhow!("no key for '{c}'"))?;
                    if found["shift"] == Value::Bool(true) && !keys.contains(&0x10) {
                        keys.push(0x10);
                    }
                    keys.push(code);
                }
            }
        }
        Ok(keys)
    }
}

fn message(error: HelperError) -> anyhow::Error {
    match error {
        HelperError::Failed(message) | HelperError::Broken(message) => anyhow!(message),
    }
}

/// A sleep that the client's cancel ends.
async fn pause(time: Duration, context: &CallContext) -> anyhow::Result<()> {
    tokio::select! {
        _ = tokio::time::sleep(time) => Ok(()),
        _ = context.cancel.cancelled() => bail!("cancelled"),
    }
}

fn display_line(display: &Display, displays: &[Display]) -> String {
    let (width, height) = view_for(display.width, display.height);
    let others: Vec<String> = displays
        .iter()
        .filter(|other| other.index != display.index)
        .map(|other| other.index.to_string())
        .collect();
    let others = if others.is_empty() {
        String::new()
    } else {
        format!(
            " Other displays: {} (switch with screenshot {{ display }}).",
            others.join(", ")
        )
    };
    let primary = if display.primary { " (primary)" } else { "" };
    format!(
        "Display {}{primary}: screenshot is {width}x{height} px (screen {}x{}). Use pixel coordinates of this image for actions.{others}",
        display.index, display.width, display.height
    )
}

fn window_line(window: &Window, displays: &[Display]) -> String {
    let flags: Vec<&str> = [(window.focused, "focused"), (window.minimized, "minimized")]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
    let flags = if flags.is_empty() {
        String::new()
    } else {
        format!(" ({})", flags.join(", "))
    };
    let place = (!window.minimized)
        .then(|| display_for(displays, window.rect()))
        .flatten()
        .map(|display| {
            let (left, top) = to_view(display, window.x, window.y);
            let (right, bottom) =
                to_view(display, window.x + window.width, window.y + window.height);
            format!(
                " display {} at ({left}, {top}) {}x{}",
                display.index,
                right - left,
                bottom - top
            )
        })
        .unwrap_or_default();
    format!(
        "handle={} [{}] \"{}\"{flags}{place}",
        window.handle, window.process, window.title
    )
}

fn number(args: &Value, key: &str) -> f64 {
    args[key].as_f64().unwrap_or(f64::NAN)
}

fn clamped(args: &Value, key: &str, default: i64, min: i64, max: i64) -> i64 {
    args[key].as_i64().unwrap_or(default).clamp(min, max)
}

fn button(args: &Value) -> &str {
    args["button"].as_str().unwrap_or("left")
}

pub struct DesktopServer {
    /// Locked for each call: the screen is one shared thing.
    state: Mutex<State>,
    ui: Option<UiCommand>,
}

impl DesktopServer {
    /// `folder` is Agent Planet's own folder for the helper script and the UI tool's state
    /// (the data folder, or a temporary one).
    pub fn new(folder: &Path) -> anyhow::Result<Self> {
        let work = folder.join("mcp-desktop");
        let command = helper::powershell(&work)?;
        let ui = ui::find_binary().map(|program| UiCommand {
            program,
            prefix: Vec::new(),
            state: Some(folder.join("desktop-ui")),
            cwd: work,
        });
        Ok(Self::with_commands(command, ui))
    }

    /// With the helper and the UI CLI given (tests use stand-ins).
    pub fn with_commands(helper: HelperCommand, ui: Option<UiCommand>) -> Self {
        DesktopServer {
            state: Mutex::new(State {
                command: helper,
                helper: None,
                current_display: 0,
            }),
            ui,
        }
    }

    async fn run(
        &self,
        name: &str,
        args: &Value,
        context: &CallContext,
    ) -> anyhow::Result<Vec<ContentBlock>> {
        // Waiting for another call to finish ends when this one is cancelled.
        let mut state = tokio::select! {
            state = self.state.lock() => state,
            _ = context.cancel.cancelled() => bail!("cancelled"),
        };
        let state = &mut *state;
        match name {
            "screenshot" => {
                let displays = state.displays().await?;
                if let Some(wanted) = args["display"].as_i64() {
                    let index = usize::try_from(wanted)
                        .ok()
                        .filter(|index| *index < displays.len());
                    let Some(index) = index else {
                        bail!(
                            "ディスプレイ {wanted} はありません（0〜{}）",
                            displays.len() - 1
                        );
                    };
                    state.current_display = index;
                }
                let display = state.pick(&displays);
                let line = display_line(&display, &displays);
                Ok(vec![
                    ContentBlock::text(line),
                    state.screenshot(&display).await?,
                ])
            }
            "zoom" => {
                let display = state.active_display().await?;
                let (width, height) = view_for(display.width, display.height);
                let [x1, y1, x2, y2] = ["x1", "y1", "x2", "y2"].map(|key| number(args, key));
                let across = |v: f64| v.max(0.0).min(f64::from(width - 1));
                let down = |v: f64| v.max(0.0).min(f64::from(height - 1));
                if [x1, y1, x2, y2].iter().any(|v| !v.is_finite()) {
                    bail!("x1, y1, x2, y2 は数値で指定してください");
                }
                let a = to_screen(&display, across(x1.min(x2)), down(y1.min(y2)))?;
                let b = to_screen(&display, across(x1.max(x2)), down(y1.max(y2)))?;
                let area = Rect {
                    x: a.0,
                    y: a.1,
                    width: (b.0 - a.0).max(1),
                    height: (b.1 - a.1).max(1),
                };
                let (out_width, out_height) = view_for(area.width, area.height);
                let note = format!(
                    "Zoomed region ({x1},{y1})-({x2},{y2}) shown at {out_width}x{out_height}."
                );
                Ok(vec![
                    ContentBlock::text(note),
                    state.capture(area, false, 80).await?,
                ])
            }
            "click" => {
                let display = state.active_display().await?;
                let (x, y) = (number(args, "x"), number(args, "y"));
                let target = to_screen(&display, x, y)?;
                let hold = match args["hold_keys"].as_str().filter(|keys| !keys.is_empty()) {
                    Some(keys) => {
                        let combos = parse_keys(keys)?;
                        state.resolve(&combos[0]).await?
                    }
                    None => Vec::new(),
                };
                let clicks = clamped(args, "clicks", 1, 1, 3);
                let button = button(args);
                state
                    .call(
                        "click",
                        json!({ "x": target.0, "y": target.1, "button": button, "count": clicks, "hold": hold }),
                    )
                    .await?;
                let kind = match clicks {
                    2 => "Double-clicked",
                    3 => "Triple-clicked",
                    _ => "Clicked",
                };
                let note = format!("{kind} {button} at ({x}, {y}).");
                state.after_action(note, args, &display, context).await
            }
            "move_mouse" => {
                let display = state.active_display().await?;
                let (x, y) = (number(args, "x"), number(args, "y"));
                let target = to_screen(&display, x, y)?;
                state
                    .call("move", json!({ "x": target.0, "y": target.1 }))
                    .await?;
                let note = format!("Moved the mouse to ({x}, {y}).");
                state.after_action(note, args, &display, context).await
            }
            "drag" => {
                let display = state.active_display().await?;
                let [sx, sy, ex, ey] =
                    ["start_x", "start_y", "end_x", "end_y"].map(|key| number(args, key));
                let from = to_screen(&display, sx, sy)?;
                let to = to_screen(&display, ex, ey)?;
                state
                    .call(
                        "drag",
                        json!({ "x1": from.0, "y1": from.1, "x2": to.0, "y2": to.1, "button": button(args) }),
                    )
                    .await?;
                let note = format!("Dragged from ({sx}, {sy}) to ({ex}, {ey}).");
                state.after_action(note, args, &display, context).await
            }
            "scroll" => {
                let display = state.active_display().await?;
                let (x, y) = (number(args, "x"), number(args, "y"));
                let target = to_screen(&display, x, y)?;
                let amount = clamped(args, "amount", 3, 1, 30);
                let direction = args["direction"].as_str().unwrap_or_default();
                let (dx, dy) = match direction {
                    "right" => (amount, 0),
                    "left" => (-amount, 0),
                    "down" => (0, amount),
                    "up" => (0, -amount),
                    _ => bail!("direction は up, down, left, right のいずれかを指定してください"),
                };
                state
                    .call(
                        "scroll",
                        json!({ "x": target.0, "y": target.1, "dx": dx, "dy": dy }),
                    )
                    .await?;
                let note = format!("Scrolled {direction} {amount} at ({x}, {y}).");
                state.after_action(note, args, &display, context).await
            }
            "type_text" => {
                let display = state.active_display().await?;
                let text = args["text"].as_str().unwrap_or_default();
                if text.is_empty() {
                    bail!("text を指定してください");
                }
                state.call("type", json!({ "text": text })).await?;
                let note = format!("Typed {} characters.", text.chars().count());
                state.after_action(note, args, &display, context).await
            }
            "press_keys" => {
                let display = state.active_display().await?;
                let spec = args["keys"].as_str().unwrap_or_default();
                let mut combos = Vec::new();
                for combo in parse_keys(spec)? {
                    combos.push(state.resolve(&combo).await?);
                }
                let repeat = clamped(args, "repeat", 1, 1, 50);
                for _ in 0..repeat {
                    for keys in &combos {
                        if context.cancel.is_cancelled() {
                            bail!("cancelled");
                        }
                        state.call("keys", json!({ "keys": keys })).await?;
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                }
                let times = if repeat > 1 {
                    format!(" x{repeat}")
                } else {
                    String::new()
                };
                let note = format!("Pressed {spec}{times}.");
                state.after_action(note, args, &display, context).await
            }
            "list_windows" => {
                let displays = state.displays().await?;
                let windows: Vec<Window> = state.items("windows").await?;
                let lines: Vec<String> = windows
                    .iter()
                    .map(|window| window_line(window, &displays))
                    .collect();
                let text = if lines.is_empty() {
                    "No windows.".to_string()
                } else {
                    lines.join("\n")
                };
                Ok(vec![ContentBlock::text(text)])
            }
            "focus_window" => {
                let (handle, label) = match args["handle"].as_i64() {
                    Some(handle) => (handle, format!("handle={handle}")),
                    None => {
                        let title = args["title"].as_str().unwrap_or_default();
                        if title.is_empty() {
                            bail!("handle か title を指定してください");
                        }
                        let query = title.to_lowercase();
                        let windows: Vec<Window> = state.items("windows").await?;
                        let found = windows
                            .iter()
                            .find(|window| window.title.to_lowercase() == query)
                            .or_else(|| {
                                windows
                                    .iter()
                                    .find(|window| window.title.to_lowercase().contains(&query))
                            });
                        let Some(found) = found else {
                            bail!("タイトルに \"{title}\" を含むウィンドウはありません");
                        };
                        (found.handle, format!("\"{}\"", found.title))
                    }
                };
                let focused = state.call("focus", json!({ "handle": handle })).await?;
                // Follow the window to its display so the next coordinates fit.
                let displays = state.displays().await?;
                let windows: Vec<Window> = state.items("windows").await?;
                let moved_to = windows
                    .iter()
                    .find(|window| window.handle == handle && !window.minimized)
                    .and_then(|window| display_for(&displays, window.rect()))
                    .and_then(|display| {
                        displays
                            .iter()
                            .position(|other| other.index == display.index)
                    });
                if let Some(index) = moved_to {
                    state.current_display = index;
                }
                let display = state.pick(&displays);
                let note = if focused["focused"] == Value::Bool(true) {
                    format!("Focused {label}.")
                } else {
                    format!("Asked Windows to focus {label}, but another window kept the focus.")
                };
                state.after_action(note, args, &display, context).await
            }
            "wait" => {
                let seconds = args["seconds"].as_f64().unwrap_or(1.0).clamp(0.1, 30.0);
                pause(Duration::from_secs_f64(seconds), context).await?;
                let displays = state.displays().await?;
                let display = state.pick(&displays);
                let line = format!("Waited {seconds}s. {}", display_line(&display, &displays));
                Ok(vec![
                    ContentBlock::text(line),
                    state.screenshot(&display).await?,
                ])
            }
            other => bail!("Unknown tool: {other}"),
        }
    }
}

#[async_trait]
impl ToolServer for DesktopServer {
    fn server_name(&self) -> &str {
        "agent-desk-desktop"
    }

    fn instructions(&self) -> Option<String> {
        // The ui_* tools are only offered when the CLI is installed.
        let ui = if self.ui.is_some() {
            UI_INSTRUCTIONS
        } else {
            ""
        };
        Some(format!("{PIXEL_INSTRUCTIONS}{ui}"))
    }

    async fn list_tools(&self) -> Vec<ToolDef> {
        let mut tools = pixel_tools();
        if self.ui.is_some() {
            tools.extend(ui::tools());
        }
        tools
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        context: CallContext,
    ) -> Option<ToolOutput> {
        if !self
            .list_tools()
            .await
            .iter()
            .any(|tool| tool.spec.name == name)
        {
            return None;
        }
        let outcome = match &self.ui {
            Some(command) if name.starts_with("ui_") => {
                // The same queue as the pixel tools: one thing happens on screen at a time.
                let _screen = self.state.lock().await;
                match ui::command_line(name, &arguments) {
                    Ok(argv) => ui::run(command, &argv)
                        .await
                        .map(|text| vec![ContentBlock::text(text)])
                        .map_err(|text| anyhow!(text)),
                    Err(error) => Err(error),
                }
            }
            _ => self.run(name, &arguments, &context).await,
        };
        Some(match outcome {
            Ok(content) => ToolOutput {
                content,
                is_error: false,
                details: None,
            },
            Err(error) => ToolOutput::error(format!("{error:#}")),
        })
    }
}

/// An object schema of `properties` plus, for an action, the screenshot options.
fn schema(properties: Value, required: &[&str], action: bool) -> Value {
    let mut properties = properties;
    if action && let Some(all) = properties.as_object_mut() {
        all.insert(
            "screenshot".into(),
            json!({ "type": "boolean", "description": "Return a screenshot after the action (default true). Set false when chaining quick actions." }),
        );
        all.insert(
            "settle_ms".into(),
            json!({ "type": "integer", "description": "Wait this long before the screenshot so the screen can update (default 500, max 5000)." }),
        );
    }
    let mut schema =
        json!({ "type": "object", "properties": properties, "additionalProperties": false });
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

fn point() -> Value {
    json!({
        "x": { "type": "integer", "description": "X in pixels of the latest screenshot." },
        "y": { "type": "integer", "description": "Y in pixels of the latest screenshot." }
    })
}

fn with_point(extra: Value) -> Value {
    let mut properties = point();
    if let (Some(all), Value::Object(extra)) = (properties.as_object_mut(), extra) {
        all.extend(extra);
    }
    properties
}

fn pixel_tools() -> Vec<ToolDef> {
    let integer = || json!({ "type": "integer" });
    let buttons = || json!({ "type": "string", "enum": ["left", "right", "middle"], "description": "Default left." });
    vec![
        ToolDef::new(
            "screenshot",
            "Take a screenshot of the user's Windows desktop (the mouse cursor is drawn in). Start here: every other action uses pixel coordinates of the latest screenshot. Pass display to switch monitors.",
            schema(
                json!({ "display": { "type": "integer", "description": "Display index (0 = primary). Stays selected for later actions." } }),
                &[],
                false,
            ),
        )
        .read_only(),
        ToolDef::new(
            "zoom",
            "Look at part of the screen at full resolution, to read small text. Coordinates stay those of the full screenshot; zooming does not change them.",
            schema(
                json!({ "x1": integer(), "y1": integer(), "x2": integer(), "y2": integer() }),
                &["x1", "y1", "x2", "y2"],
                false,
            ),
        )
        .read_only(),
        ToolDef::new(
            "click",
            "Click at a point of the latest screenshot.",
            schema(
                with_point(json!({
                    "button": buttons(),
                    "clicks": { "type": "integer", "minimum": 1, "maximum": 3, "description": "2 for a double click, 3 for a triple click. Default 1." },
                    "hold_keys": { "type": "string", "description": "Modifier keys held during the click, e.g. \"ctrl\" or \"ctrl+shift\"." }
                })),
                &["x", "y"],
                true,
            ),
        ),
        ToolDef::new(
            "move_mouse",
            "Move the mouse pointer (hover) to a point of the latest screenshot.",
            schema(point(), &["x", "y"], true),
        ),
        ToolDef::new(
            "drag",
            "Press a mouse button at one point, move to another and release (drag and drop, selecting, resizing).",
            schema(
                json!({ "start_x": integer(), "start_y": integer(), "end_x": integer(), "end_y": integer(), "button": buttons() }),
                &["start_x", "start_y", "end_x", "end_y"],
                true,
            ),
        ),
        ToolDef::new(
            "scroll",
            "Scroll with the mouse wheel over a point of the latest screenshot.",
            schema(
                with_point(json!({
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                    "amount": { "type": "integer", "minimum": 1, "maximum": 30, "description": "Wheel notches (default 3; one notch is about 3 lines)." }
                })),
                &["x", "y", "direction"],
                true,
            ),
        ),
        ToolDef::new(
            "type_text",
            "Type text into the focused window as keyboard input (any language; \"\\n\" presses Enter). Click the field first. Japanese text is sent as-is, so it does not go through IME conversion.",
            schema(json!({ "text": { "type": "string" } }), &["text"], true),
        ),
        ToolDef::new(
            "press_keys",
            "Press a key or shortcut, e.g. \"enter\", \"ctrl+s\", \"alt+tab\", \"win+r\", \"ctrl+shift+esc\". Separate several with spaces to press them in order: \"ctrl+a ctrl+c\".",
            schema(
                json!({
                    "keys": { "type": "string" },
                    "repeat": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Press the whole sequence this many times (default 1)." }
                }),
                &["keys"],
                true,
            ),
        ),
        ToolDef::new(
            "list_windows",
            "List open windows (front to back) with their handle, app and position in screenshot pixels of the display they are on.",
            schema(json!({}), &[], false),
        )
        .read_only(),
        ToolDef::new(
            "focus_window",
            "Bring a window to the front (restoring it if minimized), by handle from list_windows or by part of its title.",
            schema(
                json!({
                    "handle": integer(),
                    "title": { "type": "string", "description": "Case-insensitive part of the window title; the front-most match wins." }
                }),
                &[],
                true,
            ),
        ),
        ToolDef::new(
            "wait",
            "Wait for the screen to change (an app starting, a page loading), then take a screenshot.",
            schema(
                json!({ "seconds": { "type": "number", "minimum": 0.1, "maximum": 30, "description": "Default 1." } }),
                &[],
                false,
            ),
        )
        .read_only(),
    ]
}
