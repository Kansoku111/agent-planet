mod common;

use std::sync::{Arc, Mutex};

use ad_core::{CancellationToken, CommandResult, ContentBlock, PermissionMode, Tool, ToolOutput};
use ad_tools::{ShellKind, ShellTool};
use common::*;
use serde_json::{Value, json};

fn pwsh() -> ShellTool {
    ShellTool::new(ShellKind::Pwsh)
}

fn call(command: &str) -> Value {
    json!({ "description": "Run a test command", "command": command })
}

async fn render(result: CommandResult) -> ToolOutput {
    let ws = Workspace::new();
    let runner = FakeRunner::answering(result);
    run(
        &pwsh(),
        call("x"),
        &context(&ws.cwd, PermissionMode::FullAccess, runner),
    )
    .await
}

fn finished(exit_code: i32, output: &str) -> CommandResult {
    CommandResult {
        exit_code: Some(exit_code),
        output: output.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn hands_the_command_to_the_runner_as_it_is() {
    let ws = Workspace::new();
    let runner = FakeRunner::answering(finished(0, "hi\n"));
    let ctx = context(&ws.cwd, PermissionMode::ReadOnly, runner.clone());
    // Running is the runner's business in every mode: it sandboxes.
    let output = run(&pwsh(), call("Write-Output 'a b' | Out-Null"), &ctx).await;
    assert_eq!(ok(&output), "hi\n");
    let calls = runner.calls.lock().unwrap();
    let (request, mode) = &calls[0];
    assert_eq!(request.command, "Write-Output 'a b' | Out-Null");
    assert_eq!(request.cwd, ws.cwd);
    assert_eq!(request.timeout_ms, Some(120_000));
    assert!(request.env.is_empty() && request.writable_roots.is_empty());
    assert_eq!(*mode, PermissionMode::ReadOnly);
}

#[tokio::test]
async fn renders_output_and_markers_like_dsh() {
    assert_eq!(ok(&render(finished(0, "")).await), "(no output)");
    // A failing command is a result, not a tool error.
    assert_eq!(
        ok(&render(finished(2, "boom\n")).await),
        "boom\n[exit code: 2]"
    );
    assert_eq!(
        ok(&render(finished(1, "")).await),
        "(no output)\n[exit code: 1]"
    );

    let timed_out = CommandResult {
        timed_out: true,
        output: "partial".into(),
        ..Default::default()
    };
    assert_eq!(
        ok(&render(timed_out).await),
        "partial\n[timed out after 120000ms]"
    );
    let killed = CommandResult::default();
    assert_eq!(
        ok(&render(killed).await),
        "(no output)\n[killed by signal: (unknown)]"
    );

    let cut = CommandResult {
        truncated: true,
        ..finished(0, "tail")
    };
    assert_eq!(
        ok(&render(cut).await),
        "tail\n[output truncated; full output: (unavailable)]"
    );

    let output = render(finished(3, "x")).await;
    let details = output.details.unwrap();
    assert_eq!(details["exitCode"], 3);
    assert_eq!(details["timedOut"], false);
    assert!(details["cwd"].is_string());
}

#[tokio::test]
async fn keeps_only_the_tail_of_long_output() {
    let long = format!("START{}END", "é".repeat(100_000));
    let output = render(finished(0, &long)).await;
    let shown = ok(&output);
    assert!(shown.len() <= 64_000 + 60, "{}", shown.len());
    assert!(!shown.contains("START"));
    assert!(shown.ends_with("END\n[output truncated; full output: (unavailable)]"));
    let details = output.details.unwrap();
    assert_eq!(details["truncated"], true);
    assert_eq!(details["archiveText"], long);
}

#[tokio::test]
async fn aborts_and_runner_failures_are_errors() {
    let aborted = CommandResult {
        aborted: true,
        ..Default::default()
    };
    assert_eq!(err(&render(aborted).await), "Error: tool call aborted");

    let ws = Workspace::new();
    let runner = Arc::new(FakeRunner::default());
    *runner.result.lock().unwrap() = Some(Err("pwsh was not found".into()));
    let output = run(
        &pwsh(),
        call("x"),
        &context(&ws.cwd, PermissionMode::FullAccess, runner),
    )
    .await;
    assert_eq!(err(&output), "Error: pwsh: pwsh was not found");

    // Cancelled before it starts: the runner is never asked.
    let runner = Arc::new(FakeRunner::default());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let ctx = context(&ws.cwd, PermissionMode::FullAccess, runner.clone());
    let output = pwsh().execute("call", call("x"), &ctx, cancel, None).await;
    assert_eq!(err(&output), "Error: tool call aborted");
    assert!(runner.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn validates_arguments_and_bounds_the_timeout() {
    let ws = Workspace::new();
    let runner = FakeRunner::answering(finished(0, ""));
    let ctx = context(&ws.cwd, PermissionMode::FullAccess, runner.clone());
    for (arguments, expected) in [
        (
            json!({ "description": "d", "command": "  " }),
            "invalid command: expected a non-empty string",
        ),
        (json!({ "command": "ls" }), "description is required"),
        (
            json!({ "description": " ", "command": "ls" }),
            "invalid description: expected a non-empty string",
        ),
        (
            json!({ "description": "d", "command": "ls", "timeoutMs": 0 }),
            "invalid timeoutMs: expected a positive number, got 0",
        ),
        (
            json!({ "description": "d", "command": "ls", "timeoutMs": "5" }),
            "invalid timeoutMs",
        ),
    ] {
        let output = run(&pwsh(), arguments, &ctx).await;
        assert!(err(&output).contains(expected), "{}", text(&output));
    }
    assert!(runner.calls.lock().unwrap().is_empty());

    for (asked, given) in [(5_000, 5_000), (9_000_000, 600_000)] {
        let mut arguments = call("ls");
        arguments["timeoutMs"] = json!(asked);
        ok(&run(&pwsh(), arguments, &ctx).await);
        assert_eq!(
            runner.calls.lock().unwrap().last().unwrap().0.timeout_ms,
            Some(given)
        );
    }
}

#[tokio::test]
async fn resolves_workdir_against_the_workspace() {
    let ws = Workspace::new();
    std::fs::create_dir(ws.cwd.join("sub")).unwrap();
    ws.file("file.txt", "");
    let runner = FakeRunner::answering(finished(0, ""));
    let ctx = context(&ws.cwd, PermissionMode::FullAccess, runner.clone());
    let mut arguments = call("ls");
    arguments["workdir"] = json!("sub");
    ok(&run(&pwsh(), arguments.clone(), &ctx).await);
    arguments["workdir"] = json!(ws.outside);
    ok(&run(&pwsh(), arguments.clone(), &ctx).await);
    {
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls[0].0.cwd, ws.cwd.join("sub"));
        assert_eq!(calls[1].0.cwd, ws.outside);
        assert!(
            calls
                .iter()
                .all(|(request, _)| request.writable_roots.is_empty())
        );
    }
    for bad in ["file.txt", "missing"] {
        arguments["workdir"] = json!(bad);
        assert!(err(&run(&pwsh(), arguments.clone(), &ctx).await).contains("is not a directory"));
    }
    assert_eq!(runner.calls.lock().unwrap().len(), 2);
}

/// A runner may let a command write below its working directory, so `workdir`
/// must not move that directory out of the workspace.
#[tokio::test]
async fn workdir_cannot_widen_workspace_write() {
    let ws = Workspace::new();
    std::fs::create_dir(ws.cwd.join("sub")).unwrap();
    link_dir(&ws.cwd.join("door"), &ws.outside);
    let runner = FakeRunner::answering(finished(0, ""));
    let ctx = context(&ws.cwd, PermissionMode::WorkspaceWrite, runner.clone());
    let mut arguments = call("ls");
    for escape in [
        json!(ws.outside),
        json!(".."),
        json!("../outside"),
        json!("door"),
    ] {
        arguments["workdir"] = escape;
        let output = run(&pwsh(), arguments.clone(), &ctx).await;
        assert!(
            err(&output).contains("[sandbox: file access denied under workspace-write mode]"),
            "{}",
            text(&output)
        );
    }
    assert!(runner.calls.lock().unwrap().is_empty());

    arguments["workdir"] = json!("sub");
    ok(&run(&pwsh(), arguments.clone(), &ctx).await);
    arguments["workdir"] = json!(".");
    ok(&run(&pwsh(), arguments, &ctx).await);
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls[0].0.cwd, ws.cwd.join("sub"));
    assert_eq!(calls[0].0.writable_roots, std::slice::from_ref(&ws.cwd));
    assert_eq!(calls[1].0.cwd, ws.cwd);
    assert!(calls[1].0.writable_roots.is_empty());
}

#[tokio::test]
async fn streams_output_as_cumulative_updates() {
    let ws = Workspace::new();
    let runner = Arc::new(FakeRunner {
        result: Mutex::new(Some(Ok(finished(0, "one two three")))),
        chunks: vec!["one ", "two ", "three"],
        ..Default::default()
    });
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let on_update = Box::new(move |partial: ToolOutput| {
        let ContentBlock::Text { text } = &partial.content[0] else {
            panic!()
        };
        sink.lock().unwrap().push(text.clone());
    });
    let ctx = context(&ws.cwd, PermissionMode::FullAccess, runner);
    let output = pwsh()
        .execute(
            "call",
            call("x"),
            &ctx,
            CancellationToken::new(),
            Some(on_update),
        )
        .await;
    assert_eq!(ok(&output), "one two three");
    let seen = seen.lock().unwrap();
    // Updates are rate limited; the first arrives at once and each holds all
    // the output so far.
    assert_eq!(seen[0], "one ");
    assert!(
        seen.iter()
            .all(|partial| "one two three".starts_with(partial.as_str()))
    );
}

#[test]
fn describes_each_shell_by_its_own_name() {
    let bash = ShellTool::new(ShellKind::Bash).spec();
    assert_eq!(bash.name, "bash");
    assert!(
        bash.description
            .starts_with("Execute a bash command (`bash -c`)")
    );
    assert!(bash.description.contains("`${VAR:?}`"));
    let pwsh = pwsh().spec();
    assert_eq!(pwsh.name, "pwsh");
    assert!(
        pwsh.description
            .starts_with("Execute a PowerShell command (`pwsh -Command`)")
    );
    assert_eq!(
        pwsh.parameters["required"],
        json!(["description", "command"])
    );
    assert!(!pwsh.description.contains("5.1"));

    // The name stays, so the UI shows the call the same way.
    let legacy = ShellTool::new(ShellKind::Pwsh)
        .windows_powershell(true)
        .spec();
    assert_eq!(legacy.name, "pwsh");
    assert!(
        legacy
            .description
            .starts_with("Execute a PowerShell command (`powershell -Command`)")
    );
    assert!(legacy.description.contains("Windows PowerShell 5.1"));
    assert!(legacy.description.contains("`&&`"));
    let unchanged = ShellTool::new(ShellKind::Bash)
        .windows_powershell(true)
        .spec();
    assert_eq!(unchanged.description, bash.description);
}
