//! Against the Node test server over stdio.

mod common;

use std::time::{Duration, Instant};

use ad_core::{CancellationToken, ContentBlock, Tool as _};
use ad_mcp::{McpError, McpManager, McpServer, McpServerConfig, McpStatus, McpTransport};
use common::*;
use serde_json::json;

#[tokio::test]
async fn lists_every_page_and_calls_tools() {
    let server = start(stdio("test", &["--page-size", "3", "--noise"])).await;
    assert_eq!(server.status(), McpStatus::Connected);
    let manager = McpManager::from_servers(vec![server.clone()]).unwrap();
    let echo = tool(&manager, "mcp__test__echo");
    let spec = echo.spec();
    assert_eq!(spec.description, "Returns its text");
    assert_eq!(spec.parameters["properties"]["text"]["type"], "string");
    assert!(echo.mutates());
    assert!(!tool(&manager, "mcp__test__readonly").mutates());
    // Listed last, so every page was read. The dot is not valid in tool names.
    let dotted = manager
        .mcp_tools()
        .into_iter()
        .find(|t| t.info().name == "dot.name")
        .unwrap();
    assert!(
        dotted.name().starts_with("mcp__test__dot_name_"),
        "{}",
        dotted.name()
    );
    // The name on the wire stays the server's own.
    assert_eq!(
        call_text(&server, "dot.name", json!({})).await,
        "called dot.name"
    );

    assert_eq!(
        call_text(&server, "echo", json!({"text": "こんにちは\n2行目"})).await,
        "こんにちは\n2行目"
    );
    // Arguments that are not an object are sent as an empty one.
    assert_eq!(call_text(&server, "echo", json!("oops")).await, "");
    let structured = run(&server, "structured", json!({})).await;
    assert_eq!(structured.details.unwrap()["structured_content"]["n"], 1);
    manager.shutdown().await;
    assert_eq!(server.status(), McpStatus::Closed);
    assert!(server.tools().is_empty());
    let after = server
        .call_tool("echo", json!({}), &CancellationToken::new())
        .await;
    assert!(
        matches!(after, Err(McpError::Disconnected { .. })),
        "{after:?}"
    );
}

#[tokio::test]
async fn returns_images_and_other_content() {
    let server = start(stdio("test", &[])).await;
    let image = run(&server, "image", json!({})).await;
    assert!(
        matches!(&image.content[..], [ContentBlock::Image { media_type, data }]
        if media_type == "image/png" && data.starts_with("iVBOR"))
    );
    let mixed = run(&server, "mixed", json!({})).await;
    assert_eq!(
        text(&mixed),
        "before|<image/png>|after\nResource link: doc (file:///doc.txt)\n\
         [audio result unsupported: audio/wav]"
    );
    let bad = call_text(&server, "bad_image", json!({})).await;
    assert!(
        bad.starts_with("[image unavailable: image/png; the image data does not match"),
        "{bad}"
    );
    // A content type this client does not know must not fail the call.
    assert_eq!(
        call_text(&server, "unknown_content", json!({})).await,
        "known\n[unsupported MCP content type: hologram]"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn tool_and_protocol_errors_become_error_results() {
    let server = start(stdio("test", &[])).await;
    let failed = run(&server, "fail", json!({})).await;
    assert!(failed.is_error);
    assert_eq!(text(&failed), "the tool failed");
    let rejected = run(&server, "rpc_error", json!({})).await;
    assert!(rejected.is_error);
    assert!(
        text(&rejected).contains("bad parameters (code -32602)"),
        "{}",
        text(&rejected)
    );
    assert_eq!(
        call_text(&server, "echo", json!({"text": "ok"})).await,
        "ok"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn call_timeout_cancels_the_request_and_keeps_the_connection() {
    let mut config = stdio("test", &[]);
    config.tool_timeout = Some(Duration::from_millis(400));
    let server = start(config).await;
    let began = Instant::now();
    let output = run(&server, "slow", json!({"ms": 30000})).await;
    assert!(output.is_error);
    assert!(
        text(&output).contains("timed out after 0.4 s"),
        "{}",
        text(&output)
    );
    assert!(began.elapsed() < Duration::from_secs(10));
    let seen = call_text(&server, "cancelled", json!({})).await;
    assert_eq!(seen, r#"[{"tool":"slow","reason":"request timeout"}]"#);
    server.shutdown().await;
}

#[tokio::test]
async fn cancelling_a_call_ends_it_and_tells_the_server() {
    let server = start(stdio("test", &[])).await;
    let cancel = CancellationToken::new();
    tokio::spawn({
        let cancel = cancel.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel.cancel();
        }
    });
    let began = Instant::now();
    let output = run_with_cancel(&server, "slow", json!({"ms": 30000}), cancel).await;
    assert!(output.is_error);
    assert!(text(&output).contains("cancelled"), "{}", text(&output));
    assert!(began.elapsed() < Duration::from_secs(10));
    let seen = call_text(&server, "cancelled", json!({})).await;
    assert_eq!(seen, r#"[{"tool":"slow","reason":"cancelled"}]"#);
    // An already cancelled call is never sent.
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = server.call_tool("crash", json!({}), &cancel).await;
    assert!(matches!(result, Err(McpError::Cancelled)), "{result:?}");
    assert_eq!(
        call_text(&server, "echo", json!({"text": "ok"})).await,
        "ok"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn startup_timeout_kills_the_process() {
    let dir = TempDir::new("hang");
    let pid_file = dir.file("pid");
    let mut config = stdio("test", &["--hang-init", "--pid-file", &pid_file]);
    config.startup_timeout = Duration::from_secs(3);
    let began = Instant::now();
    let error = McpServer::start(config, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("startup timed out after 3 s"),
        "{error}"
    );
    assert!(began.elapsed() < Duration::from_secs(15));
    assert_process_gone(read_pid(&pid_file)).await;
}

#[tokio::test]
async fn cancelling_startup_kills_the_process() {
    let dir = TempDir::new("cancel-start");
    let pid_file = dir.file("pid");
    let cancel = CancellationToken::new();
    let config = stdio("test", &["--hang-init", "--pid-file", &pid_file]);
    let starting = tokio::spawn({
        let cancel = cancel.clone();
        async move { McpServer::start(config, &cancel).await.map(|_| ()) }
    });
    for _ in 0..200 {
        if std::fs::read_to_string(&pid_file).is_ok_and(|s| !s.is_empty()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    cancel.cancel();
    let result = starting.await.unwrap();
    assert!(matches!(result, Err(McpError::Cancelled)), "{result:?}");
    assert_process_gone(read_pid(&pid_file)).await;
}

#[tokio::test]
async fn startup_failure_reports_exit_status_and_stderr_without_secrets() {
    let mut config = stdio("test", &["--exit-on-start"]);
    set_env(&mut config, "TEST_API_KEY", "sk-test-0000");
    let error = McpServer::start(config, &CancellationToken::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("`test` failed to start"), "{error}");
    assert!(error.contains("cannot start: missing setting"), "{error}");
    assert!(error.contains('3'), "{error}");
    assert!(!error.contains("sk-test-0000"), "{error}");
    assert!(error.contains("[redacted]"), "{error}");

    let missing = McpServer::start(
        McpServerConfig::stdio("nope", "ad-mcp-no-such-command", Vec::<String>::new()),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(missing.contains("ad-mcp-no-such-command"), "{missing}");
}

#[tokio::test]
async fn passes_environment_and_working_directory() {
    let dir = TempDir::new("cwd");
    let mut config = stdio("test", &[]).with_cwd(&dir.0);
    set_env(&mut config, "AD_MCP_EXPLICIT_TOKEN", "given-on-purpose");
    let server = start(config).await;
    assert_eq!(
        call_text(&server, "env", json!({"name": "AD_MCP_EXPLICIT_TOKEN"})).await,
        "given-on-purpose"
    );
    let cwd = std::path::PathBuf::from(call_text(&server, "cwd", json!({})).await);
    assert_eq!(cwd.canonicalize().unwrap(), dir.0.canonicalize().unwrap());
    server.shutdown().await;
}

#[tokio::test]
async fn reconnects_after_a_crash() {
    let mut config = stdio("test", &[]);
    config.reconnect.initial_delay = Duration::from_millis(100);
    let server = start(config).await;
    let first = call_text(&server, "pid", json!({})).await;
    let crashed = run(&server, "crash", json!({})).await;
    assert!(crashed.is_error);
    assert!(
        text(&crashed).contains("connection closed during the call"),
        "{}",
        text(&crashed)
    );
    wait_connected(&server, 2).await;
    let second = call_text(&server, "pid", json!({})).await;
    assert_ne!(first, second);
    server.shutdown().await;
    assert_process_gone(second.parse().unwrap()).await;
}

#[tokio::test]
async fn gives_up_after_the_attempt_budget_and_can_be_restarted() {
    let dir = TempDir::new("give-up");
    let fail_file = dir.file("fail");
    let mut config = stdio("test", &["--fail-file", &fail_file]);
    config.reconnect.initial_delay = Duration::from_millis(50);
    config.reconnect.max_attempts = 2;
    let server = start(config).await;
    std::fs::write(&fail_file, "").unwrap();
    run(&server, "crash", json!({})).await;
    wait_for(&server, "giving up", |s| {
        matches!(s.status, McpStatus::Failed { .. })
    })
    .await;
    let McpStatus::Failed { reason } = server.status() else {
        unreachable!()
    };
    assert!(
        reason.contains("gave up after 2 reconnect attempts"),
        "{reason}"
    );
    assert!(reason.contains("fail file present"), "{reason}");
    assert!(server.tools().is_empty());
    let call = server
        .call_tool("echo", json!({}), &CancellationToken::new())
        .await;
    assert!(
        matches!(call, Err(McpError::Disconnected { .. })),
        "{call:?}"
    );

    // A manual reconnect reports its failure, and succeeds once fixed.
    assert!(server.reconnect().await.is_err());
    std::fs::remove_file(&fail_file).unwrap();
    // The failed manual attempt started a new round of retries in the
    // background; asking again connects right away whichever gets there first.
    server.reconnect().await.unwrap();
    assert_eq!(server.status(), McpStatus::Connected);
    assert_eq!(
        call_text(&server, "echo", json!({"text": "back"})).await,
        "back"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn shutdown_during_reconnection_stops_retrying() {
    let dir = TempDir::new("stop-retry");
    let fail_file = dir.file("fail");
    let mut config = stdio("test", &["--fail-file", &fail_file]);
    config.reconnect.initial_delay = Duration::from_secs(20);
    let server = start(config).await;
    std::fs::write(&fail_file, "").unwrap();
    run(&server, "crash", json!({})).await;
    // The reason names how the process ended.
    wait_for(&server, "reconnecting", |s| {
        matches!(&s.status, McpStatus::Reconnecting { last_error, .. }
            if last_error.contains("crashing on request"))
    })
    .await;
    // Tools stay listed while reconnecting.
    assert!(!server.tools().is_empty());
    let began = Instant::now();
    server.shutdown().await;
    assert!(began.elapsed() < Duration::from_secs(10));
    assert_eq!(server.status(), McpStatus::Closed);
}

#[tokio::test]
async fn refreshes_the_tool_list_when_it_changes() {
    let server = start(stdio("test", &[])).await;
    assert!(!server.tools().iter().any(|t| t.name == "extra"));
    call_text(&server, "add_tool", json!({})).await;
    wait_for(&server, "the new tool", |s| {
        s.tools.iter().any(|t| t.name == "extra")
    })
    .await;
    assert_eq!(call_text(&server, "extra", json!({})).await, "extra");
    server.shutdown().await;
}

#[tokio::test]
async fn shutdown_and_drop_kill_the_whole_process_tree() {
    let server = start(stdio("test", &["--grandchild"])).await;
    let parent: u32 = call_text(&server, "pid", json!({})).await.parse().unwrap();
    let child: u32 = call_text(&server, "grandchild", json!({}))
        .await
        .parse()
        .unwrap();
    assert!(process_alive(parent) && process_alive(child));
    server.shutdown().await;
    assert_process_gone(parent).await;
    assert_process_gone(child).await;

    let server = start(stdio("test", &["--grandchild"])).await;
    let parent: u32 = call_text(&server, "pid", json!({})).await.parse().unwrap();
    let child: u32 = call_text(&server, "grandchild", json!({}))
        .await
        .parse()
        .unwrap();
    drop(server);
    assert_process_gone(parent).await;
    assert_process_gone(child).await;
}

#[tokio::test]
async fn a_server_that_ignores_closed_stdin_is_killed() {
    let server = start(stdio("test", &["--ignore-eof"])).await;
    let pid: u32 = call_text(&server, "pid", json!({})).await.parse().unwrap();
    let began = Instant::now();
    server.shutdown().await;
    assert!(
        began.elapsed() < Duration::from_secs(8),
        "{:?}",
        began.elapsed()
    );
    assert_process_gone(pid).await;
}

/// The pipe never reaches end of file, so only the process exit shows the loss.
#[tokio::test]
async fn notices_a_dead_server_whose_stdout_a_grandchild_keeps_open() {
    let mut config = stdio("test", &["--grandchild-holds-stdout"]);
    config.reconnect.initial_delay = Duration::from_millis(100);
    let server = start(config).await;
    let orphan: u32 = call_text(&server, "grandchild", json!({}))
        .await
        .parse()
        .unwrap();
    let began = Instant::now();
    let crashed = run(&server, "crash", json!({})).await;
    assert!(
        text(&crashed).contains("connection closed during the call"),
        "{}",
        text(&crashed)
    );
    // Only after the grace period for the pipe, yet well before the 20 s call
    // timeout of these tests.
    let elapsed = began.elapsed();
    assert!(
        elapsed >= Duration::from_secs(4) && elapsed < Duration::from_secs(15),
        "{elapsed:?}"
    );
    wait_connected(&server, 2).await;
    assert_process_gone(orphan).await;
    server.shutdown().await;
}

#[tokio::test]
async fn exposes_bounded_server_instructions() {
    let manager = McpManager::start(
        vec![
            stdio("a", &["--instructions", "Use A carefully.\n"]),
            stdio("b", &["--no-tools"]),
        ],
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        manager.instructions().unwrap(),
        "### MCP server: a\n\nUse A carefully."
    );
    // A server without the tools capability is not asked for them.
    assert!(manager.server("b").unwrap().tools().is_empty());
    manager.shutdown().await;

    let mut config = stdio("a", &["--instructions", "Use A carefully."]);
    config.max_instruction_bytes = 8;
    let error = McpServer::start(config, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("instructions exceed 8 bytes"),
        "{error}"
    );
}

#[tokio::test]
async fn falls_back_to_discover_for_servers_without_initialize() {
    let server = start(stdio("test", &["--modern-only", "--instructions", "new"])).await;
    assert_eq!(
        call_text(&server, "echo", json!({"text": "modern"})).await,
        "modern"
    );
    assert_eq!(
        server.instructions().as_deref(),
        Some("### MCP server: test\n\nnew")
    );
    server.shutdown().await;
}

#[tokio::test]
async fn manager_rejects_duplicates_and_separates_colliding_tool_names() {
    let error = McpManager::start(
        vec![stdio("a b", &[]), stdio("a b", &[])],
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("duplicate server name"),
        "{error}"
    );

    // `a` + `b__c` and `a__b` + `c` both spell mcp__a__b__c.
    let manager = McpManager::start(
        vec![
            stdio("a", &["--tool", "b__c"]),
            stdio("a__b", &["--tool", "c"]),
        ],
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let names: Vec<String> = manager.tools().iter().map(|t| t.spec().name).collect();
    let mut unique = names.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), names.len());
    assert!(names.contains(&"mcp__a__b__c".to_string()));
    let renamed = manager
        .mcp_tools()
        .into_iter()
        .find(|t| t.server().name() == "a__b" && t.info().name == "c")
        .unwrap();
    assert!(
        renamed.name().starts_with("mcp__a__b__c_"),
        "{}",
        renamed.name()
    );
    // Order follows the configuration and is the same every time.
    assert_eq!(
        names,
        manager
            .tools()
            .iter()
            .map(|t| t.spec().name)
            .collect::<Vec<_>>()
    );
    assert!(names[0].starts_with("mcp__a__") && names.last().unwrap().starts_with("mcp__a__b__"));
    manager.shutdown().await;
}

#[tokio::test]
async fn one_failed_server_stops_the_others() {
    // Sequential (custom names) and concurrent (built-in names).
    for names in [["custom", "broken"], ["chrome", "history"]] {
        let dir = TempDir::new("fail-fast");
        let pid_file = dir.file("pid");
        let mut configs = vec![
            stdio(names[0], &["--pid-file", &pid_file]),
            stdio(names[1], &["--exit-on-start"]),
        ];
        if names[0] == "chrome" {
            // The failing one is first to finish; the slow one must be aborted.
            configs[0] = stdio(names[0], &["--hang-init", "--pid-file", &pid_file]);
        }
        let began = Instant::now();
        let error = McpManager::start(configs, &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(&format!("`{}`", names[1])),
            "{error}"
        );
        assert!(began.elapsed() < Duration::from_secs(15));
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            assert_process_gone(pid.trim().parse().unwrap()).await;
        }
    }
}

/// npm installs MCP servers as `name.cmd` next to an extensionless script.
#[cfg(windows)]
#[tokio::test]
async fn starts_batch_shims_and_kills_what_they_started() {
    let dir = TempDir::new("shim dir with space");
    std::fs::write(
        dir.0.join("fake-mcp.cmd"),
        format!("@echo off\r\nnode \"{}\" %*\r\n", script()),
    )
    .unwrap();
    std::fs::write(dir.0.join("fake-mcp"), "#!/bin/sh\n").unwrap();
    let tricky = ["plain", "with space", "a&b|c<d>e^f", "100%PATH%", "q\"uote"];
    let mut config = McpServerConfig::stdio(
        "shim",
        "fake-mcp",
        [&["--grandchild"][..], &tricky[..]].concat(),
    );
    let path = format!(
        "{};{}",
        dir.0.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    if let McpTransport::Stdio { env, .. } = &mut config.transport {
        env.insert("PATH".into(), path);
    }
    let server = start(config).await;
    let seen: Vec<String> =
        serde_json::from_str(&call_text(&server, "args", json!({})).await).unwrap();
    // cmd.exe must neither split nor expand the arguments.
    assert_eq!(&seen[1..], &tricky, "{seen:?}");
    let node: u32 = call_text(&server, "pid", json!({})).await.parse().unwrap();
    let grandchild: u32 = call_text(&server, "grandchild", json!({}))
        .await
        .parse()
        .unwrap();
    server.shutdown().await;
    assert_process_gone(node).await;
    assert_process_gone(grandchild).await;
}
