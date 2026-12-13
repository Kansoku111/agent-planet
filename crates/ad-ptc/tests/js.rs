//! The `js` tool against the real engine (ptc/engine) and the real sandbox runner: no model,
//! no network. Skipped when Node or the engine's packages are missing.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ad_core::{CancellationToken, PermissionMode, Tool, ToolContext, ToolOutput};
use ad_ptc::{Engines, Host, JsTool, Limits, Locator, NoHost, ShCall, TURN_NOTE};
use ad_sandbox::{SandboxOptions, SandboxRunner};
use async_trait::async_trait;
use serde_json::{Value, json};

struct Fixture {
    _dir: tempfile::TempDir,
    ws: PathBuf,
    outside: PathBuf,
    runner: Arc<SandboxRunner>,
    engines: Arc<Engines>,
}

impl Fixture {
    fn new(limits: Limits) -> Option<Self> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let engines = Engines::new(Locator::with(vec![root], None), limits);
        if let Err(reason) = engines.setup() {
            eprintln!("skipped: {reason}");
            return None;
        }
        // Under Cargo's temp folder: the system one may let everyone write, which the
        // workspace-write sandbox cannot restrict (ad-sandbox README).
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let runner = Arc::new(SandboxRunner::new(SandboxOptions::new(
            dir.path().join("state"),
        )));
        Some(Self {
            ws,
            outside,
            runner,
            engines: Arc::new(engines),
            _dir: dir,
        })
    }

    fn tool(&self, key: &str, host: Arc<dyn Host>) -> JsTool {
        JsTool::new(
            self.engines.clone(),
            key,
            self.engines.setup().unwrap(),
            host,
            "js".into(),
        )
    }

    fn ctx(&self, mode: PermissionMode) -> ToolContext {
        ToolContext {
            cwd: self.ws.clone(),
            mode,
            runner: self.runner.clone(),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.engines.close_all();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                let _ = runtime.block_on(self.runner.revoke_grants());
            });
        });
    }
}

fn text(output: &ToolOutput) -> String {
    output
        .content
        .iter()
        .filter_map(|block| match block {
            ad_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

async fn call(tool: &JsTool, ctx: &ToolContext, arguments: Value) -> ToolOutput {
    tool.execute("call-1", arguments, ctx, CancellationToken::new(), None)
        .await
}

/// Approves or refuses, and records what it saw.
#[derive(Default)]
struct Recorder {
    approve: bool,
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl Host for Recorder {
    async fn escalate(&self, call: &ShCall) -> Result<PermissionMode, String> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("ask {} {:?}", call.command, call.justification));
        match self.approve {
            true => Ok(PermissionMode::FullAccess),
            false => Err("refused".into()),
        }
    }

    fn started(&self, call: &ShCall) {
        self.seen
            .lock()
            .unwrap()
            .push(format!("start {} under {}", call.id, call.parent_call_id));
    }

    fn finished(
        &self,
        call: &ShCall,
        _result: Option<&ad_core::CommandResult>,
        text: String,
    ) -> String {
        self.seen.lock().unwrap().push(format!("end {}", call.id));
        text
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn names_persist_and_sh_goes_through_the_runner() {
    let Some(fixture) = Fixture::new(Limits::default()) else {
        return;
    };
    let host = Arc::new(Recorder::default());
    let tool = fixture.tool("t1", host.clone());
    let ctx = fixture.ctx(PermissionMode::WorkspaceWrite);

    let first = call(&tool, &ctx, json!({ "code": "const n = 40; await write('a.txt', data.t); 'ok'", "data": { "t": "a`${b}\\c" } })).await;
    assert_eq!(text(&first), "ok", "{first:?}");
    assert!(!first.is_error);
    assert_eq!(
        std::fs::read_to_string(fixture.ws.join("a.txt")).unwrap(),
        "a`${b}\\c"
    );
    // The file it wrote, for the UI's edit marks.
    let changes = &first.details.as_ref().expect("details")["changes"];
    assert_eq!(
        (&changes[0]["added"], &changes[0]["created"]),
        (&json!(1), &json!(true)),
        "{changes}"
    );
    assert!(
        Path::new(changes[0]["path"].as_str().unwrap()).ends_with("ws/a.txt"),
        "{changes}"
    );
    // How often it called each helper, for the UI's count.
    assert_eq!(
        first.details.as_ref().unwrap()["ops"],
        json!({ "write": 1 })
    );

    // Two commands at once, each relayed and answered while the cell runs.
    let code =
        "const [a, b] = await Promise.all([sh('echo one'), sh('exit 3')]); [n + 2, a.trim(), b]";
    let second = call(&tool, &ctx, json!({ "code": code })).await;
    let shown = text(&second);
    assert!(
        shown.contains("42") && shown.contains("'one'") && shown.contains("[exit 3]"),
        "{shown}"
    );
    // A cell that changed nothing still says what it called.
    assert_eq!(
        second.details.as_ref().unwrap(),
        &json!({ "ops": { "sh": 2 } })
    );
    let seen = host.seen.lock().unwrap().clone();
    assert!(
        seen.iter()
            .any(|line| line == "start call-1/sh-1 under call-1"),
        "{seen:?}"
    );
    assert_eq!(
        seen.iter().filter(|line| line.starts_with("end ")).count(),
        2,
        "{seen:?}"
    );

    let thrown = call(&tool, &ctx, json!({ "code": "const kept = 1; missing.x" })).await;
    assert!(thrown.is_error);
    assert!(
        text(&thrown).starts_with("ReferenceError: missing is not defined"),
        "{}",
        text(&thrown)
    );
    assert_eq!(
        text(&call(&tool, &ctx, json!({ "code": "kept" })).await),
        "1"
    );
    assert!(call(&tool, &ctx, json!({})).await.is_error);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_engine_and_its_commands_keep_the_mode() {
    let Some(fixture) = Fixture::new(Limits::default()) else {
        return;
    };
    let outside = fixture
        .outside
        .join("cell.txt")
        .to_string_lossy()
        .replace('\\', "/");
    let shell_target = fixture.outside.join("shell.txt");
    let refused = Arc::new(Recorder::default());
    let tool = fixture.tool("t1", refused.clone());
    let ctx = fixture.ctx(PermissionMode::WorkspaceWrite);

    // The cell itself cannot write outside the folder: the engine is sandboxed too.
    // The last statement must be an expression for the cell to return it.
    let code = format!(
        "let r; try {{ fs.writeFileSync('{outside}', 'x'); r = 'wrote' }} catch (e) {{ r = e.code }}; r"
    );
    assert_eq!(
        text(&call(&tool, &ctx, json!({ "code": code })).await),
        "EPERM"
    );
    assert!(!fixture.outside.join("cell.txt").exists());

    // A command asking for more is refused by the host and not run.
    let write = format!("Set-Content -LiteralPath '{}' x", shell_target.display());
    let code = "await sh(data.c, { sandbox_permissions: 'danger-full-access', justification: 'needs it' })";
    let output = text(&call(&tool, &ctx, json!({ "code": code, "data": { "c": write } })).await);
    assert_eq!(output, "[not run: refused]");
    assert!(!shell_target.exists());

    // Without a host to ask, the same is refused as well.
    let lonely = fixture.tool("t2", Arc::new(NoHost));
    let output = text(
        &call(
            &lonely,
            &ctx,
            json!({ "code": code, "data": { "c": write } }),
        )
        .await,
    );
    assert!(
        output.starts_with("[not run: there is no one to approve"),
        "{output}"
    );

    // Approved, it runs in the wider mode; the cell's other commands keep the task's.
    let approving = Arc::new(Recorder {
        approve: true,
        ..Recorder::default()
    });
    let tool = fixture.tool("t3", approving.clone());
    call(&tool, &ctx, json!({ "code": code, "data": { "c": write } })).await;
    assert!(shell_target.exists());
    assert!(
        approving
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("ask Set-Content") && line.contains("needs it"))
    );
    let outside_cwd = call(&tool, &ctx, json!({ "code": format!("await sh('echo hi', {{ cwd: '{}' }})", fixture.outside.display().to_string().replace('\\', "/")) })).await;
    assert!(
        text(&outside_cwd).contains("outside the task folder"),
        "{}",
        text(&outside_cwd)
    );

    // Read-only: nothing is written, not even in the task folder.
    let ro = fixture.tool("t4", Arc::new(NoHost));
    let ctx = fixture.ctx(PermissionMode::ReadOnly);
    let output = call(&ro, &ctx, json!({ "code": "let r; try { await write('ro.txt', 'x'); r = 'wrote' } catch (e) { r = e.code }; r" })).await;
    assert_eq!(text(&output), "EPERM");
    assert!(!fixture.ws.join("ro.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_and_timing_out_end_the_engine_and_the_model_hears_of_it() {
    let limits = Limits {
        cell_timeout: Duration::from_secs(3),
        ..Limits::default()
    };
    let Some(fixture) = Fixture::new(limits) else {
        return;
    };
    let tool = fixture.tool("t1", Arc::new(NoHost));
    let ctx = fixture.ctx(PermissionMode::WorkspaceWrite);
    let mode = PermissionMode::WorkspaceWrite;

    // A new app knows nothing of the engine: a conversation with js calls is told.
    assert_eq!(
        fixture.engines.turn_note("t1", mode, &fixture.ws, true),
        Some(TURN_NOTE)
    );
    assert_eq!(
        fixture.engines.turn_note("t1", mode, &fixture.ws, true),
        None
    );
    assert_eq!(
        fixture.engines.turn_note("other", mode, &fixture.ws, false),
        None
    );

    call(&tool, &ctx, json!({ "code": "const kept = 1" })).await;
    // Stopped while a command runs: the cell, its command and the engine end.
    let cancel = CancellationToken::new();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        stopper.cancel();
    });
    let started = std::time::Instant::now();
    let stopped = tool
        .execute(
            "call-2",
            json!({ "code": "await sh('Start-Sleep -Seconds 60')" }),
            &ctx,
            cancel,
            None,
        )
        .await;
    assert!(stopped.is_error);
    assert!(text(&stopped).starts_with("[aborted"), "{}", text(&stopped));
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(!fixture.engines.running("t1"));
    // The next turn starts with the note, once.
    assert_eq!(
        fixture.engines.turn_note("t1", mode, &fixture.ws, true),
        Some(TURN_NOTE)
    );
    let gone = call(&tool, &ctx, json!({ "code": "typeof kept" })).await;
    assert_eq!(text(&gone), "undefined");

    // A cell over its time limit ends the engine; its output says the variables are lost.
    call(&tool, &ctx, json!({ "code": "const again = 1" })).await;
    let slow = call(
        &tool,
        &ctx,
        json!({ "code": "await new Promise((r) => setTimeout(r, 20000))" }),
    )
    .await;
    assert!(
        text(&slow).contains("timed out after 3 s; the REPL was restarted"),
        "{}",
        text(&slow)
    );
    // Already told, so no second note.
    assert_eq!(
        text(&call(&tool, &ctx, json!({ "code": "typeof again" })).await),
        "undefined"
    );
    // A call may ask for longer than the default.
    let longer = call(
        &tool,
        &ctx,
        json!({ "code": "await new Promise((r) => setTimeout(r, 4000)); 'done'", "timeout": 10 }),
    )
    .await;
    assert_eq!(text(&longer), "done");

    // Another mode restarts the engine; the cell says so.
    call(&tool, &ctx, json!({ "code": "const before = 1" })).await;
    let other = fixture.ctx(PermissionMode::FullAccess);
    let output = text(&call(&tool, &other, json!({ "code": "typeof before" })).await);
    assert!(
        output.starts_with("[the JavaScript REPL was restarted"),
        "{output}"
    );
    assert!(output.ends_with("undefined"), "{output}");

    // Closing (a stopped turn while no cell runs) is noted at the next turn.
    fixture.engines.close("t1");
    assert_eq!(
        fixture
            .engines
            .turn_note("t1", PermissionMode::FullAccess, &fixture.ws, true),
        Some(TURN_NOTE)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn only_so_many_engines_are_kept() {
    let limits = Limits {
        max_engines: 2,
        keep_recent: Duration::ZERO,
        ..Limits::default()
    };
    let Some(fixture) = Fixture::new(limits) else {
        return;
    };
    let ctx = fixture.ctx(PermissionMode::WorkspaceWrite);
    for key in ["a", "b", "c"] {
        let tool = fixture.tool(key, Arc::new(NoHost));
        call(&tool, &ctx, json!({ "code": "1" })).await;
    }
    let running: Vec<bool> = ["a", "b", "c"]
        .iter()
        .map(|key| fixture.engines.running(key))
        .collect();
    assert_eq!(running, [false, true, true]);
    // The ended one is told on its next turn.
    assert_eq!(
        fixture
            .engines
            .turn_note("a", PermissionMode::WorkspaceWrite, &fixture.ws, true),
        Some(TURN_NOTE)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn engines_in_recent_use_outlive_the_limit() {
    let limits = Limits {
        max_engines: 2,
        ..Limits::default()
    };
    let Some(fixture) = Fixture::new(limits) else {
        return;
    };
    let ctx = fixture.ctx(PermissionMode::WorkspaceWrite);
    for key in ["a", "b", "c"] {
        let tool = fixture.tool(key, Arc::new(NoHost));
        call(&tool, &ctx, json!({ "code": "globalThis.kept = 1" })).await;
    }
    assert!(
        ["a", "b", "c"]
            .iter()
            .all(|key| fixture.engines.running(key))
    );
    // The first task's names are still there on its next call.
    let tool = fixture.tool("a", Arc::new(NoHost));
    let output = text(&call(&tool, &ctx, json!({ "code": "kept" })).await);
    assert_eq!(output, "1");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_node_is_a_reason() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let engines = Engines::new(
        Locator::with(vec![root], Some(PathBuf::from("Z:/no/node.exe"))),
        Limits::default(),
    );
    let reason = engines.setup().unwrap_err();
    // Without the engine's packages installed, that is the reason instead.
    assert!(
        reason.contains("Node.js") || reason.contains("acorn"),
        "{reason}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn odd_output_and_unawaited_commands_do_not_hang_the_call() {
    let limits = Limits {
        cell_timeout: Duration::from_secs(20),
        ..Limits::default()
    };
    let Some(fixture) = Fixture::new(limits) else {
        return;
    };
    let host = Arc::new(Recorder::default());
    let tool = fixture.tool("t1", host.clone());
    let ctx = fixture.ctx(PermissionMode::WorkspaceWrite);
    let run = |code: &str| call(&tool, &ctx, json!({ "code": code }));

    run("const kept = 1").await;
    // A string cut inside an emoji used to make a reply the host could not parse.
    let cut = run("'a\u{1F600}b'.slice(0, 2)").await;
    assert_eq!(text(&cut), "a\u{FFFD}", "{cut:?}");
    let long = run("console.log('x'.repeat(17999) + '\u{1F600}' + 'y'.repeat(40000))").await;
    assert!(text(&long).contains("characters cut"), "{long:?}");

    // Written past the engine's capture: shown, and the reply still arrives.
    let direct = run("fs.writeSync(1, 'abc'); 'done'").await;
    assert_eq!(text(&direct), "[written straight to stdout:]\nabc\ndone");
    let child = run("require('child_process').spawnSync(process.execPath, ['-e', \"process.stdout.write('hi')\"], { stdio: 'inherit' }).status").await;
    assert_eq!(
        text(&child),
        "[written straight to stdout:]\nhi\n0",
        "{child:?}"
    );

    // A command the cell did not await is stopped and settled, so awaiting it later returns.
    let started = std::time::Instant::now();
    let left = run("const p = sh('Start-Sleep -Seconds 30'); 'started'").await;
    assert!(
        text(&left).starts_with("started\n[1 sh command(s) were still running"),
        "{left:?}"
    );
    assert_eq!(text(&run("await p").await), "[aborted]");
    assert!(started.elapsed() < Duration::from_secs(15));
    // Its item was closed too.
    let seen = host.seen.lock().unwrap().clone();
    assert!(
        seen.iter().any(|line| line == "end call-1/sh-1"),
        "{seen:?}"
    );

    // A timeout too large for a Duration is capped instead of panicking.
    let huge = call(&tool, &ctx, json!({ "code": "kept", "timeout": 1e30 })).await;
    assert_eq!(text(&huge), "1");
    assert_eq!(text(&run("kept").await), "1");
}

/// Keeps earlier results: answers `recall`, and records the arguments it was given.
#[derive(Default)]
struct Store {
    seen: Mutex<Vec<Value>>,
}

#[async_trait]
impl Host for Store {
    async fn escalate(&self, _call: &ShCall) -> Result<PermissionMode, String> {
        Err("no".into())
    }

    fn recall_enabled(&self) -> bool {
        true
    }

    async fn recall(&self, args: Value) -> Result<ToolOutput, String> {
        self.seen.lock().unwrap().push(args.clone());
        let id = args["id"]
            .as_str()
            .or(args["query"].as_str())
            .unwrap_or_default();
        match (args["action"].as_str().unwrap_or_default(), id) {
            ("read", "boom") => Err("no such result".into()),
            ("errors", _) => Ok(ToolOutput::error("the store is broken")),
            (_, "slow") => {
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(ToolOutput::text("late"))
            }
            ("image", "text-only") => Ok(ToolOutput::text("that result has no image")),
            ("image", _) => Ok(ToolOutput {
                content: vec![
                    ad_core::ContentBlock::text("image 1 of 2"),
                    ad_core::ContentBlock::Image {
                        media_type: "image/png".into(),
                        data: "iVBORw0KGgo=".into(),
                    },
                    ad_core::ContentBlock::Image {
                        media_type: "image/png".into(),
                        data: "second".into(),
                    },
                ],
                is_error: false,
                details: None,
            }),
            (action, _) => Ok(ToolOutput::text(format!("{action} found: {args}"))),
        }
    }
}

fn details(output: &ToolOutput) -> &Value {
    output.details.as_ref().expect("details")
}

#[tokio::test(flavor = "multi_thread")]
async fn recall_gives_text_images_and_the_unclipped_output_to_a_host_that_keeps_results() {
    let Some(fixture) = Fixture::new(Limits::default()) else {
        return;
    };
    let store = Arc::new(Store::default());
    let tool = fixture.tool("t1", store.clone());
    let ctx = fixture.ctx(PermissionMode::WorkspaceWrite);

    // The text is an ordinary string; the arguments arrive as the cell gave them.
    let first = call(&tool, &ctx, json!({ "code": "const a = await recall.search('q', 2); [typeof a, a.split(' ')[0], (await recall.read('r1', 3, 4, 1)).length > 0].join()" })).await;
    assert_eq!(text(&first), "string,search,true", "{first:?}");
    assert_eq!(
        store.seen.lock().unwrap().clone(),
        vec![
            json!({ "action": "search", "query": "q", "offset": 2 }),
            json!({ "action": "read", "id": "r1", "from": 3, "count": 4, "offset": 1 }),
        ]
    );
    assert_eq!(details(&first)["ops"], json!({ "recall": 2 }));
    // Nothing was clipped, so the text is whole and there is no second copy of it.
    assert!(details(&first).get("archiveText").is_none());
    assert!(details(&first).get("archiveIncomplete").is_none());

    // A failure throws in the cell, for the text of an Err and of an error output alike.
    let boom = call(&tool, &ctx, json!({ "code": "await recall.read('boom')" })).await;
    assert!(boom.is_error);
    assert!(text(&boom).contains("Error: no such result"), "{boom:?}");
    assert_eq!(details(&boom)["ops"]["recall"], json!(1));
    let broken = call(
        &tool,
        &ctx,
        json!({ "code": "let m; try { await recall.errors() } catch (e) { m = e.message } m" }),
    )
    .await;
    assert_eq!(text(&broken), "the store is broken", "{broken:?}");

    // An image goes into the result and never into the cell; one per call.
    let image = call(&tool, &ctx, json!({ "code": "const one = await recall.image('i1'); let two; try { await recall.image('i2') } catch (e) { two = e.message } one + ' / ' + two" })).await;
    assert!(
        text(&image).starts_with("image 1 of 2 / a call adds one image at most"),
        "{image:?}"
    );
    assert_eq!(image.content.len(), 2, "{image:?}");
    assert_eq!(
        image.content[1],
        ad_core::ContentBlock::Image {
            media_type: "image/png".into(),
            data: "iVBORw0KGgo=".into()
        }
    );
    // The refused one never reached the host.
    let asked = store.seen.lock().unwrap().clone();
    assert_eq!(
        asked
            .iter()
            .filter(|args| args["action"] == "image")
            .count(),
        1,
        "{asked:?}"
    );
    // A result with no image does not use up the call's one.
    let none = call(
        &tool,
        &ctx,
        json!({ "code": "await recall.image('text-only'); await recall.image('i3')" }),
    )
    .await;
    assert_eq!(none.content.len(), 2, "{none:?}");
    // The next call has its own.
    let again = call(&tool, &ctx, json!({ "code": "await recall.image('i4')" })).await;
    assert_eq!(again.content.len(), 2, "{again:?}");

    // The unclipped output: the model's text is clipped as before, the archive is whole.
    let long = call(
        &tool,
        &ctx,
        json!({ "code": "console.log('x'.repeat(40000))" }),
    )
    .await;
    assert!(text(&long).contains("characters cut"), "{long:?}");
    assert_eq!(
        details(&long)["archiveText"].as_str().unwrap().len(),
        40_000
    );
    // Past a megabyte there is no archive text, and it says so.
    let huge = call(&tool, &ctx, json!({ "code": "'y'.repeat(2000000)" })).await;
    assert!(text(&huge).contains("characters cut"), "{huge:?}");
    assert_eq!(details(&huge)["archiveIncomplete"], json!(true));
    assert!(details(&huge).get("archiveText").is_none());
    // Written straight to stdout belongs to both.
    let direct = call(
        &tool,
        &ctx,
        json!({ "code": "fs.writeSync(1, 'abc'); 'done'" }),
    )
    .await;
    assert_eq!(text(&direct), "[written straight to stdout:]\nabc\ndone");
    assert!(details(&direct).get("archiveText").is_none());
    assert!(details(&direct).get("archiveIncomplete").is_none());
    // The stdout lines of a cell that wrote a lot are cut too, so its archive is incomplete.
    // The stdout lines of a cell that wrote a lot are cut too, so its archive is incomplete.
    let flood = call(&tool, &ctx, json!({ "code": "for (let i = 0; i < 400; i++) fs.writeSync(1, 'a'.repeat(99) + '\\n'); 1" })).await;
    assert!(text(&flood).contains("[... more cut]"), "{flood:?}");
    assert_eq!(details(&flood)["archiveIncomplete"], json!(true));
    // The note of a restarted engine belongs to the archive as it does to the text.
    let other = fixture.ctx(PermissionMode::FullAccess);
    let restarted = call(
        &tool,
        &other,
        json!({ "code": "console.log('z'.repeat(40000))" }),
    )
    .await;
    assert!(text(&restarted).starts_with("[the JavaScript REPL was restarted"));
    let archive = details(&restarted)["archiveText"].as_str().unwrap();
    assert!(
        archive.starts_with("[the JavaScript REPL was restarted"),
        "{archive}"
    );
    assert_eq!(archive.len(), text(&restarted).find('z').unwrap() + 40_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_without_a_store_sees_nothing_of_recall() {
    let Some(fixture) = Fixture::new(Limits::default()) else {
        return;
    };
    let tool = fixture.tool("t1", Arc::new(NoHost));
    let ctx = fixture.ctx(PermissionMode::WorkspaceWrite);
    let output = call(
        &tool,
        &ctx,
        json!({ "code": "const recall = 5; recall + 1" }),
    )
    .await;
    assert_eq!(text(&output), "6");
    // The name stays the cell's own, and the details are what they were.
    assert_eq!(
        text(&call(&tool, &ctx, json!({ "code": "recall" })).await),
        "5"
    );
    assert_eq!(output.details.as_ref().unwrap(), &json!({ "ops": {} }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recall_in_flight_ends_with_its_cell() {
    let limits = Limits {
        cell_timeout: Duration::from_secs(3),
        ..Limits::default()
    };
    let Some(fixture) = Fixture::new(limits) else {
        return;
    };
    let tool = fixture.tool("t1", Arc::new(Store::default()));
    let ctx = fixture.ctx(PermissionMode::WorkspaceWrite);

    // One that was not awaited is stopped when the cell returns, and rejects when awaited later.
    let left = call(
        &tool,
        &ctx,
        json!({ "code": "const p = recall.read('slow'); 'started'" }),
    )
    .await;
    assert!(
        text(&left).starts_with("started\n[1 recall call(s) were still running"),
        "{left:?}"
    );
    assert_eq!(details(&left)["ops"]["recall"], json!(1));
    let later = call(&tool, &ctx, json!({ "code": "await p" })).await;
    assert_eq!(text(&later), "[aborted]", "{later:?}");

    // One awaited past the cell's time limit: the usual timeout, and the call still counts.
    let slow = call(
        &tool,
        &ctx,
        json!({ "code": "await recall.search('slow')" }),
    )
    .await;
    assert!(text(&slow).contains("timed out after 3 s"), "{slow:?}");
    assert_eq!(details(&slow)["ops"], json!({ "recall": 1 }));
    assert!(details(&slow).get("archiveText").is_none());
    // The engine is back for the next cell.
    assert_eq!(
        text(&call(&tool, &ctx, json!({ "code": "1 + 1" })).await),
        "2"
    );

    // Stopped by the user while the recall runs: the cell, its recall and the engine end.
    let cancel = CancellationToken::new();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        stopper.cancel();
    });
    let stopped = tool
        .execute(
            "call-9",
            json!({ "code": "await recall.search('slow')" }),
            &ctx,
            cancel,
            None,
        )
        .await;
    assert!(stopped.is_error);
    assert!(text(&stopped).starts_with("[aborted"), "{stopped:?}");
    assert_eq!(details(&stopped)["ops"], json!({ "recall": 1 }));
}
