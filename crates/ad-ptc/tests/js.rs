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
