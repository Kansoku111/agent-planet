//! GP against the scripted app-server in ../fake, and a check of every message against the
//! protocol schemas vendored from `codex app-server generate-json-schema` (../../schema).

#![allow(dead_code)] // Each test binary uses its own part.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ad_codex::runner::Event as RunnerEvent;
use ad_codex::{Event, Gp, Image, NewTask, Options, Program, Timing};
use ad_core::Usage;
use serde_json::{Value, json};
use tokio::sync::mpsc;

pub fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// A data folder with a workspace, removed when the test ends.
pub struct Folder(pub PathBuf);

impl Folder {
    pub fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("ad-codex-test-{}", uuid::Uuid::new_v4().simple()));
        for sub in ["home/attachments", "workspace", "my-pc"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        Folder(dir)
    }

    pub fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    pub fn workspace(&self) -> PathBuf {
        self.0.join("workspace")
    }

    pub fn log(&self) -> PathBuf {
        self.0.join("fake.log")
    }

    /// What the fake app-server does: `signedIn`, `completeLogin` (ms), ...
    pub fn control(&self, value: Value) {
        std::fs::write(self.0.join("control.json"), value.to_string()).unwrap();
    }

    /// The fake's log, one entry per line.
    pub fn entries(&self) -> Vec<Value> {
        std::fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// The messages the app sent with `method`.
    pub fn sent(&self, method: &str) -> Vec<Value> {
        self.entries()
            .into_iter()
            .filter(|entry| entry["in"]["method"] == method)
            .map(|entry| entry["in"]["params"].clone())
            .collect()
    }

    pub fn starts(&self) -> Vec<Value> {
        self.entries()
            .into_iter()
            .filter_map(|entry| entry.get("start").cloned())
            .collect()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn fake_program(folder: &Folder) -> Program {
    let script = crate_dir().join("tests/fake/app-server.mjs");
    Program {
        path: "node".into(),
        args: [
            script.to_string_lossy().into_owned(),
            "--log".into(),
            folder.log().to_string_lossy().into_owned(),
            "--control".into(),
            folder.0.join("control.json").to_string_lossy().into_owned(),
        ]
        .to_vec(),
    }
}

pub struct Setup {
    pub gp: Arc<Gp>,
    events: mpsc::UnboundedReceiver<Event>,
    /// Everything received, in order.
    pub seen: Vec<Event>,
    pub opened: Arc<Mutex<Vec<String>>>,
}

pub fn timing() -> Timing {
    Timing {
        idle: Duration::from_secs(60),
        request_timeout: Duration::from_secs(20),
        stop_timeout: Duration::from_secs(10),
        login_timeout: Duration::from_secs(60),
        image_timeout: Duration::from_secs(20),
    }
}

pub fn open(folder: &Folder) -> Setup {
    open_with(folder, timing())
}

pub fn open_with(folder: &Folder, timing: Timing) -> Setup {
    let (sender, events) = mpsc::unbounded_channel();
    let opened: Arc<Mutex<Vec<String>>> = Arc::default();
    let pages = opened.clone();
    let program = fake_program(folder);
    let gp = Gp::open(Options {
        data_home: folder.home(),
        attachments: folder.home().join("attachments"),
        work_cwd: folder.0.join("my-pc"),
        program: Arc::new(move || Ok(program.clone())),
        open_url: Arc::new(move |url: &str| {
            pages.lock().unwrap().push(url.to_string());
            Ok(())
        }),
        instructions: Arc::new(|task: &ad_codex::store::Meta| match task.team_role() {
            Some("quiet") => String::new(),
            _ => "Answer in Japanese.".into(),
        }),
        // $1 per input token and $2 per output token of the Luna model only.
        price: Arc::new(|model: &str, usage: &Usage, _| {
            (model == "gpt-6-luna").then_some(usage.input as f64 + 2.0 * usage.output as f64)
        }),
        trusted_mcp: vec!["agent_desk".into()],
        mcp_guidance: vec![("agent_desk".into(), "Use the Agent Planet tools.".into())],
        sink: Arc::new(move |event| {
            let _ = sender.send(event);
        }),
        timing,
    })
    .unwrap();
    Setup {
        gp,
        events,
        seen: Vec::new(),
        opened,
    }
}

impl Setup {
    /// The next event that `found` accepts. Events are consumed up to it, so that waits see
    /// them in order.
    pub async fn wait<T>(&mut self, what: &str, mut found: impl FnMut(&Event) -> Option<T>) -> T {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let event = tokio::time::timeout_at(deadline, self.events.recv())
                .await
                .unwrap_or_else(|_| panic!("no {what}; saw {:#?}", self.seen))
                .expect("the sink is gone");
            self.seen.push(event.clone());
            if let Some(value) = found(&event) {
                return value;
            }
        }
    }

    /// Like `wait`, for events whose order is not fixed: also looks at those seen.
    pub async fn wait_or_seen<T>(
        &mut self,
        what: &str,
        mut found: impl FnMut(&Event) -> Option<T>,
    ) -> T {
        match self.seen.iter().find_map(&mut found) {
            Some(value) => value,
            None => self.wait(what, found).await,
        }
    }

    pub async fn finished(&mut self, task: &str) -> &'static str {
        let task = task.to_string();
        self.wait("finished turn", move |event| match event {
            Event::Runner(RunnerEvent::Finished { task_id, status }) if *task_id == task => {
                Some(*status)
            }
            _ => None,
        })
        .await
    }

    /// Waits for a pending request of the task and returns it.
    pub async fn pending(&mut self, task: &str) -> Value {
        loop {
            if let Some(first) = self.gp.runner.pending_permissions(task).first() {
                return first.clone();
            }
            self.wait("approval", |event| {
                matches!(event, Event::Runner(RunnerEvent::Approval { .. })).then_some(())
            })
            .await;
        }
    }

    /// Waits until the running turn has an agent item whose text contains `part`.
    pub async fn said(&mut self, task: &str, part: &str) {
        let (task, part) = (task.to_string(), part.to_string());
        self.wait("agent message", move |event| match event {
            Event::Runner(RunnerEvent::Turn { task_id, turn }) if *task_id == task => turn["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| {
                    item["type"] == "agent" && item["text"].as_str().unwrap_or("").contains(&part)
                })
                .then_some(()),
            _ => None,
        })
        .await;
    }

    pub async fn create(&self, folder: &Folder) -> String {
        let task = self
            .gp
            .runner
            .create(NewTask {
                workspace: folder.workspace().to_string_lossy().into_owned(),
                model: Some("gpt-6-luna".into()),
                effort: Some("low".into()),
                ..NewTask::default()
            })
            .await
            .unwrap();
        task["id"].as_str().unwrap().to_string()
    }

    pub async fn send(&self, task: &str, text: &str) {
        self.gp
            .runner
            .send(task, text, Vec::<Image>::new())
            .await
            .unwrap();
    }

    pub fn last_turn(&self, task: &str) -> Value {
        self.gp.runner.turns(task).unwrap().pop().unwrap()
    }

    /// The text of the last agent message of the last turn.
    pub fn answer(&self, task: &str) -> String {
        self.last_turn(task)["items"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|item| item["type"] == "agent")
            .and_then(|item| item["text"].as_str())
            .unwrap_or("")
            .to_string()
    }
}

// ------------------------------------------------------------------ schema check

fn schema(file: &str) -> Value {
    let path = crate_dir().join("schema").join(file);
    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
}

fn is_type(value: &Value, name: &str) -> bool {
    match name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        _ => false,
    }
}

/// Enough of JSON Schema for the generated protocol schemas: whether `value` fits.
fn matches(schema: &Value, value: &Value, root: &Value, at: &str) -> Result<(), String> {
    let schema = match schema {
        Value::Bool(true) => return Ok(()),
        Value::Object(schema) => schema,
        other => return Err(format!("{at}: unsupported schema {other}")),
    };
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let name = reference.rsplit('/').next().unwrap();
        matches(&root["definitions"][name], value, root, at)?;
    }
    for part in schema
        .get("allOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        matches(part, value, root, at)?;
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(options) = schema.get(key).and_then(Value::as_array) {
            let mut errors = Vec::new();
            if !options.iter().any(|option| {
                matches(option, value, root, at)
                    .map_err(|error| errors.push(error))
                    .is_ok()
            }) {
                return Err(format!(
                    "{at}: matches no {key} option: {}",
                    errors.join("; ")
                ));
            }
        }
    }
    if let Some(types) = schema.get("type") {
        let names: Vec<&str> = match types {
            Value::String(name) => vec![name.as_str()],
            Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !names.iter().any(|name| is_type(value, name)) {
            return Err(format!("{at}: {value} is not {names:?}"));
        }
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array)
        && !values.contains(value)
    {
        return Err(format!("{at}: {value} is not one of {values:?}"));
    }
    if let Some(constant) = schema.get("const")
        && constant != value
    {
        return Err(format!("{at}: {value} is not {constant}"));
    }
    if let Some(object) = value.as_object() {
        for required in schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !object.contains_key(required) {
                return Err(format!("{at}: {required} is missing"));
            }
        }
        let properties = schema.get("properties").and_then(Value::as_object);
        for (key, field) in object {
            let path = format!("{at}.{key}");
            match properties.and_then(|properties| properties.get(key)) {
                Some(known) => matches(known, field, root, &path)?,
                None => match schema.get("additionalProperties") {
                    Some(Value::Bool(false)) => return Err(format!("{path}: not allowed")),
                    Some(Value::Bool(true)) | None => {}
                    Some(other) => matches(other, field, root, &path)?,
                },
            }
        }
    }
    if let (Some(items), Some(array)) = (schema.get("items"), value.as_array()) {
        for (index, item) in array.iter().enumerate() {
            matches(items, item, root, &format!("{at}[{index}]"))?;
        }
    }
    Ok(())
}

/// The schema objects that apply to `value`: this one and those it composes (of the unions,
/// the options that fit).
fn parts<'a>(
    schema: &'a Value,
    value: &Value,
    root: &'a Value,
    found: &mut Vec<&'a serde_json::Map<String, Value>>,
) {
    let Some(object) = schema.as_object() else {
        return;
    };
    found.push(object);
    if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
        let name = reference.rsplit('/').next().unwrap();
        parts(&root["definitions"][name], value, root, found);
    }
    for part in object
        .get("allOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        parts(part, value, root, found);
    }
    for key in ["anyOf", "oneOf"] {
        for option in object
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if matches(option, value, root, "$").is_ok() {
                parts(option, value, root, found);
            }
        }
    }
}

/// Stricter than JSON Schema: a field an object schema does not name is an error, so that a
/// misspelt field is caught.
fn unknown(schemas: &[&Value], value: &Value, root: &Value, at: &str) -> Result<(), String> {
    let mut found = Vec::new();
    for schema in schemas {
        parts(schema, value, root, &mut found);
    }
    if let Some(object) = value.as_object() {
        let closed = found.iter().any(|part| part.contains_key("properties"));
        for (key, field) in object {
            let path = format!("{at}.{key}");
            let mut known: Vec<&Value> = found
                .iter()
                .filter_map(|part| part.get("properties")?.get(key))
                .collect();
            if known.is_empty() {
                let open: Vec<&Value> = found
                    .iter()
                    .filter_map(|part| part.get("additionalProperties"))
                    .filter(|extra| **extra != Value::Bool(false))
                    .collect();
                if open.is_empty() && closed {
                    return Err(format!("{path}: unknown field"));
                }
                known = open;
            }
            // `true` as a schema takes anything.
            if !known.contains(&&Value::Bool(true)) {
                unknown(&known, field, root, &path)?;
            }
        }
    }
    if let Some(array) = value.as_array() {
        let items: Vec<&Value> = found.iter().filter_map(|part| part.get("items")).collect();
        for (index, item) in array.iter().enumerate() {
            unknown(&items, item, root, &format!("{at}[{index}]"))?;
        }
    }
    Ok(())
}

fn check(schema: &Value, value: &Value, root: &Value, at: &str) -> Result<(), String> {
    matches(schema, value, root, at)?;
    unknown(&[schema], value, root, at)
}

fn validate(file: &str, value: &Value) -> Result<(), String> {
    let schema = schema(file);
    check(&schema, value, &schema, "$").map_err(|error| format!("{file}: {error}"))
}

/// The schema of a request's parameters; `None` for requests without any.
fn params_schema(method: &str) -> Option<Option<&'static str>> {
    Some(match method {
        "initialize" => Some("v1/InitializeParams.json"),
        "account/read" => Some("v2/GetAccountParams.json"),
        "account/login/start" => Some("v2/LoginAccountParams.json"),
        "account/login/cancel" => Some("v2/CancelLoginAccountParams.json"),
        "account/logout" | "account/rateLimits/read" => None,
        "model/list" => Some("v2/ModelListParams.json"),
        "skills/list" => Some("v2/SkillsListParams.json"),
        "thread/start" => Some("v2/ThreadStartParams.json"),
        "thread/resume" => Some("v2/ThreadResumeParams.json"),
        "thread/unsubscribe" => Some("v2/ThreadUnsubscribeParams.json"),
        "thread/fork" => Some("v2/ThreadForkParams.json"),
        "thread/turns/list" => Some("v2/ThreadTurnsListParams.json"),
        "turn/start" => Some("v2/TurnStartParams.json"),
        "turn/steer" => Some("v2/TurnSteerParams.json"),
        "turn/interrupt" => Some("v2/TurnInterruptParams.json"),
        _ => return None,
    })
}

fn response_schema(method: &str) -> Option<&'static str> {
    Some(match method {
        "item/commandExecution/requestApproval" => "CommandExecutionRequestApprovalResponse.json",
        "item/fileChange/requestApproval" => "FileChangeRequestApprovalResponse.json",
        "item/tool/requestUserInput" => "ToolRequestUserInputResponse.json",
        "mcpServer/elicitation/request" => "McpServerElicitationRequestResponse.json",
        _ => return None,
    })
}

/// Every message the app sent must fit the protocol, and so must the fake's notifications
/// and requests, so that the tests exercise real shapes.
pub fn assert_conforms(folder: &Folder) {
    let mut asked = std::collections::HashMap::new();
    let mut errors = Vec::new();
    for entry in folder.entries() {
        if let Some(out) = entry.get("out") {
            let Some(method) = out["method"].as_str() else {
                continue;
            };
            let result = if out.get("id").is_some() {
                asked.insert(out["id"].to_string(), method.to_string());
                validate("ServerRequest.json", out)
            } else {
                validate("ServerNotification.json", out)
            };
            if let Err(error) = result {
                errors.push(format!("fake {method}: {error}"));
            }
            continue;
        }
        let Some(message) = entry.get("in") else {
            continue;
        };
        if message.get("jsonrpc").is_some() {
            errors.push("the protocol has no jsonrpc field".into());
        }
        match message["method"].as_str() {
            Some("initialized") => {
                if let Err(error) = validate(
                    "ClientNotification.json",
                    &json!({ "method": "initialized" }),
                ) {
                    errors.push(error);
                }
            }
            Some(method) => match params_schema(method) {
                None => errors.push(format!("unexpected request {method}")),
                Some(None) => {
                    if message.get("params").is_some() {
                        errors.push(format!("{method} takes no parameters"));
                    }
                }
                Some(Some(file)) => {
                    if let Err(error) = validate(file, &message["params"]) {
                        errors.push(format!("{method}: {error}"));
                    }
                }
            },
            // The answer to a request of the fake's.
            None => {
                if let (Some(method), Some(result)) =
                    (asked.get(&message["id"].to_string()), message.get("result"))
                    && let Some(file) = response_schema(method)
                    && let Err(error) = validate(file, result)
                {
                    errors.push(format!("answer to {method}: {error}"));
                }
            }
        }
    }
    assert!(errors.is_empty(), "{errors:#?}");
}

pub fn png() -> Vec<u8> {
    [
        &[0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a][..],
        &[0u8; 16],
    ]
    .concat()
}

pub fn add_attachment(folder: &Folder) -> Image {
    let file = format!("{}.png", uuid::Uuid::new_v4());
    std::fs::write(folder.home().join("attachments").join(&file), png()).unwrap();
    Image {
        file,
        mime_type: "image/png".into(),
        name: "shot.png".into(),
    }
}

pub fn exists(path: &Path) -> bool {
    path.exists()
}
