//! The Codex sign-in, usage limits and image generation against the scripted app-server.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ad_codex::images::{Enabled, Folders};
use ad_codex::{Event, LoginState};
use common::{Folder, assert_conforms, open, open_with, timing};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

fn always() -> Enabled {
    Arc::new(|| true)
}

#[tokio::test]
async fn sign_in_models_usage_and_sign_out() {
    let folder = Folder::new();
    folder.control(json!({ "signedIn": false, "completeLogin": 150 }));
    let mut setup = open(&folder);
    setup.gp.start();
    assert_eq!(setup.gp.usage()["status"], "signed-out");
    assert!(
        folder.starts().is_empty(),
        "nothing to read before a first sign-in"
    );

    let state = setup.gp.login(false).await.unwrap();
    assert_eq!(state, LoginState::Browser);
    assert_eq!(
        *setup.opened.lock().unwrap(),
        ["https://auth.example/authorize"]
    );
    setup
        .wait("login done", |event| {
            matches!(event, Event::Login(LoginState::Done)).then_some(())
        })
        .await;
    setup
        .wait("models", |event| match event {
            Event::Runner(ad_codex::runner::Event::Models(models)) if models.len() == 2 => Some(()),
            _ => None,
        })
        .await;
    // The limits and the models arrive in either order.
    let usage = setup
        .wait_or_seen("usage", |event| match event {
            Event::Usage(usage) if usage["status"] == "ok" => Some(usage.clone()),
            _ => None,
        })
        .await;
    assert_eq!(usage["windows"][0]["label"], "5時間");
    assert_eq!(usage["windows"][1]["usedPercent"], 50.0);
    assert!(setup.gp.account.current().signed_in);
    assert_eq!(
        setup.gp.account.current().email.as_deref(),
        Some("user@example.com")
    );
    // Fresh limits are not read again.
    let reads = folder.sent("account/rateLimits/read").len();
    setup.gp.usage_within(Duration::from_secs(60)).await;
    assert_eq!(folder.sent("account/rateLimits/read").len(), reads);
    setup.gp.usage_within(Duration::ZERO).await;
    assert_eq!(folder.sent("account/rateLimits/read").len(), reads + 1);
    // An ordinary turn may have drawn images: the limits are read again, once.
    setup.gp.ordinary_turn_ended();
    setup.gp.ordinary_turn_ended();
    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert_eq!(folder.sent("account/rateLimits/read").len(), reads + 2);

    setup.gp.logout().await.unwrap();
    assert!(!setup.gp.account.current().signed_in);
    assert_eq!(setup.gp.usage()["status"], "signed-out");
    setup.gp.shutdown().await;
    assert_conforms(&folder);

    // The account server is told to refuse everything and keeps nothing.
    let account_start = folder
        .starts()
        .into_iter()
        .find(|start| {
            start["args"]
                .as_array()
                .unwrap()
                .contains(&json!("features.image_generation=true"))
        })
        .unwrap();
    assert!(
        account_start["cwd"]
            .as_str()
            .unwrap()
            .ends_with("empty-cwd")
    );
    let runtime: Vec<_> = std::fs::read_dir(folder.home().join("codex-home/runtime-state"))
        .unwrap()
        .collect();
    assert!(runtime.is_empty(), "{runtime:?}");
}

const EXPIRED: &str = "failed to fetch codex rate limits: GET /wham/usage failed: 401 Unauthorized; body={\"error\":{\"code\":\"token_expired\"}}";

#[tokio::test]
async fn usage_recovers_an_expired_token_even_with_two_readers() {
    let folder = Folder::new();
    folder.control(json!({ "limitsError": EXPIRED, "afterRefresh": { "limitsError": null } }));
    let setup = open(&folder);
    let (first, second) = tokio::join!(
        setup.gp.refresh_usage(),
        setup.gp.usage_within(Duration::ZERO)
    );
    for usage in [first, second, setup.gp.usage()] {
        assert_eq!(usage["status"], "ok", "{usage}");
        assert_eq!(usage["windows"][0]["usedPercent"], 25.0);
    }
    let reads = folder.sent("account/read");
    assert_eq!(
        reads.iter().filter(|p| p["refreshToken"] == true).count(),
        1
    );
    assert_eq!(folder.sent("account/rateLimits/read").len(), 3);
    setup.gp.shutdown().await;
    assert_conforms(&folder);
}

#[tokio::test]
async fn usage_retries_only_auth_failures_and_only_once_while_signed_in() {
    for (error, mut control, status, reads, refreshes) in [
        (EXPIRED, json!({}), "error", 2, 1),
        (
            EXPIRED,
            json!({ "refreshError": "refresh rejected" }),
            "error",
            1,
            1,
        ),
        (
            EXPIRED,
            json!({ "afterRefresh": { "signedIn": false } }),
            "signed-out",
            1,
            1,
        ),
        ("503 Service Unavailable", json!({}), "error", 1, 0),
    ] {
        let folder = Folder::new();
        control["limitsError"] = json!(error);
        folder.control(control);
        let setup = open(&folder);
        let usage = setup.gp.refresh_usage().await;
        assert_eq!(usage["status"], status);
        assert!(!usage.to_string().contains(error));
        assert_eq!(folder.sent("account/rateLimits/read").len(), reads);
        let accounts = folder.sent("account/read");
        assert_eq!(
            accounts
                .iter()
                .filter(|p| p["refreshToken"] == true)
                .count(),
            refreshes
        );
        setup.gp.shutdown().await;
        assert_conforms(&folder);
    }
}

#[tokio::test]
async fn a_device_code_sign_in_can_be_cancelled_and_keeps_the_server_up() {
    let folder = Folder::new();
    folder.control(json!({ "signedIn": false }));
    let mut setup = open_with(
        &folder,
        ad_codex::Timing {
            idle: Duration::from_millis(200),
            ..timing()
        },
    );
    let state = setup.gp.login(true).await.unwrap();
    assert_eq!(
        state.to_json(),
        json!({ "phase": "device", "userCode": "ABCD-1234", "verificationUri": "https://auth.example/device" })
    );
    assert_eq!(
        *setup.opened.lock().unwrap(),
        ["https://auth.example/device"]
    );
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(setup.gp.account.server.running(), "waiting for the user");
    setup.gp.account.cancel_login().await;
    assert_eq!(setup.gp.account.login_state(), LoginState::Idle);
    assert_eq!(folder.sent("account/login/cancel").len(), 1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while setup.gp.account.server.running() {
        assert!(tokio::time::Instant::now() < deadline, "still running");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let phases: Vec<String> = {
        let mut phases = Vec::new();
        setup
            .wait("idle", |event| {
                if let Event::Login(state) = event {
                    phases.push(state.to_json()["phase"].as_str().unwrap().to_string());
                    return (*state == LoginState::Idle && phases.len() > 2).then_some(());
                }
                None
            })
            .await;
        phases
    };
    assert_eq!(phases, ["idle", "starting", "device", "idle"]);
    assert_conforms(&folder);
}

#[tokio::test]
async fn images_are_drawn_one_at_a_time_and_saved_without_overwriting() {
    let folder = Folder::new();
    let setup = open(&folder);
    let workspace = folder.workspace();
    let previews = folder.home().join("attachments");
    let folders = || Folders {
        workspace: &workspace,
        previews: &previews,
    };
    let arguments = json!({ "prompt": "slow red fox", "format": "webp", "size": "1024x1024" });
    let enabled = always();
    let keep = CancellationToken::new();
    let (first, second) = tokio::join!(
        setup
            .gp
            .images
            .generate(&arguments, folders(), &enabled, &keep),
        setup
            .gp
            .images
            .generate(&arguments, folders(), &enabled, &keep),
    );
    let (first, second) = (first.unwrap(), second.unwrap());
    assert!(
        first.starts_with(
            "Saved the image to generated-images/slow-red-fox.png (unknown size, png, 2 KB, "
        ),
        "{first}"
    );
    assert!(
        second.contains("generated-images/slow-red-fox-2.png"),
        "{second}"
    );
    assert!(first.contains("Requested webp; Codex returned png"));
    assert!(first.contains("Prompt the image model used: A revised prompt"));
    assert!(first.contains("Codex token usage: 1000 input, 100 output."));
    let preview = first
        .lines()
        .find_map(|line| line.strip_prefix("[agent-desk-preview] "))
        .unwrap();
    assert!(previews.join(preview).is_file());
    // Codex's own copy and the image conversations are gone.
    let left: Vec<_> = std::fs::read_dir(folder.home().join("codex-home/generated_images"))
        .unwrap()
        .collect();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(folder.sent("thread/unsubscribe").len(), 2);
    let start = folder.sent("thread/start").remove(0);
    assert_eq!(start["model"], "gpt-6-luna");
    assert_eq!(start["ephemeral"], true);
    assert_eq!(start["sandbox"], "read-only");
    // One after the other: the second conversation starts after the first left.
    let order: Vec<String> = folder
        .entries()
        .iter()
        .filter_map(|entry| entry["in"]["method"].as_str().map(str::to_string))
        .filter(|method| method.starts_with("thread/"))
        .collect();
    assert_eq!(
        order,
        [
            "thread/start",
            "thread/unsubscribe",
            "thread/start",
            "thread/unsubscribe"
        ]
    );

    let error = setup
        .gp
        .images
        .generate(
            &json!({ "prompt": "refuse this" }),
            folders(),
            &enabled,
            &keep,
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Codex image turn failed: refused");

    // Switched off while it waits in the queue.
    let on = Arc::new(AtomicBool::new(true));
    let switch = on.clone();
    let enabled: Enabled = Arc::new(move || switch.load(Ordering::SeqCst));
    let slow = json!({ "prompt": "slow one" });
    let queued = json!({ "prompt": "queued one" });
    let started = folder.sent("thread/start").len();
    let (running, waiting, ()) = tokio::join!(
        setup.gp.images.generate(&slow, folders(), &enabled, &keep),
        setup
            .gp
            .images
            .generate(&queued, folders(), &enabled, &keep),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            on.store(false, Ordering::SeqCst);
        }
    );
    running.unwrap();
    assert_eq!(
        waiting.unwrap_err().to_string(),
        "画像生成は設定で無効になっています。"
    );
    assert_eq!(folder.sent("thread/start").len(), started + 1);

    folder.control(json!({ "signedIn": false }));
    let error = setup
        .gp
        .images
        .generate(&json!({ "prompt": "p" }), folders(), &always(), &keep)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("サインインしてください"),
        "{error}"
    );
    assert_conforms(&folder);
}

#[tokio::test]
async fn an_image_that_never_comes_times_out_and_is_interrupted() {
    let folder = Folder::new();
    let setup = open_with(
        &folder,
        ad_codex::Timing {
            image_timeout: Duration::from_millis(500),
            ..timing()
        },
    );
    let workspace = folder.workspace();
    let previews = folder.home().join("attachments");
    let error = setup
        .gp
        .images
        .generate(
            &json!({ "prompt": "never ends" }),
            Folders {
                workspace: &workspace,
                previews: &previews,
            },
            &always(),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Codex image generation timed out");
    assert_eq!(folder.sent("turn/interrupt").len(), 1);
    assert_eq!(folder.sent("thread/unsubscribe").len(), 1);
    assert!(!workspace.join("generated-images").exists());
    assert_conforms(&folder);
}

#[tokio::test]
async fn a_cancelled_image_interrupts_the_codex_turn() {
    let folder = Folder::new();
    let setup = open(&folder);
    let workspace = folder.workspace();
    let previews = folder.home().join("attachments");
    let folders = || Folders {
        workspace: &workspace,
        previews: &previews,
    };
    let cancel = CancellationToken::new();
    let waiting = CancellationToken::new();
    let enabled = always();
    let arguments = json!({ "prompt": "never ends" });
    let (drawn, queued, ()) = tokio::join!(
        setup
            .gp
            .images
            .generate(&arguments, folders(), &enabled, &cancel),
        setup
            .gp
            .images
            .generate(&arguments, folders(), &enabled, &waiting),
        async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while folder.sent("turn/start").is_empty() {
                assert!(tokio::time::Instant::now() < deadline, "no turn");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // The queued one first: it never reaches Codex.
            waiting.cancel();
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        }
    );
    for result in [drawn, queued] {
        assert_eq!(
            result.unwrap_err().to_string(),
            "画像の生成を中止しました。"
        );
    }
    assert_eq!(folder.sent("thread/start").len(), 1);
    assert_eq!(folder.sent("turn/interrupt").len(), 1);
    assert_eq!(folder.sent("thread/unsubscribe").len(), 1);
    assert!(!workspace.join("generated-images").exists());
    assert_conforms(&folder);
    setup.gp.shutdown().await;
}

#[tokio::test]
async fn nothing_starts_after_shutdown() {
    let folder = Folder::new();
    let setup = open(&folder);
    setup.gp.account.read().await.unwrap();
    setup.gp.shutdown().await;
    let started = folder.starts().len();
    // As a read of the usage limits that was still waiting would.
    assert_eq!(setup.gp.refresh_usage().await["status"], "error");
    let error = setup.gp.account.read().await.unwrap_err();
    assert_eq!(error.to_string(), "アプリを終了しています");
    assert!(setup.gp.runner.models(true).await.is_err());
    assert_eq!(folder.starts().len(), started);
}

#[tokio::test]
async fn the_account_server_refuses_every_request_to_the_client() {
    let folder = Folder::new();
    folder.control(json!({ "askOnRead": true }));
    let setup = open(&folder);
    let account = setup.gp.account.read().await.unwrap();
    let value: Value = serde_json::to_value(&account).unwrap();
    assert_eq!(
        value,
        json!({ "signedIn": true, "email": "user@example.com", "plan": "plus" })
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let answer = loop {
        let answer = folder.entries().into_iter().find_map(|entry| {
            let message = entry.get("in")?;
            message.get("method").is_none().then(|| message.clone())
        });
        if let Some(answer) = answer {
            break answer;
        }
        assert!(tokio::time::Instant::now() < deadline, "no answer");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(
        answer["error"],
        json!({ "code": -32601, "message": "Agent Planet image runtime does not allow this operation" })
    );
    setup.gp.shutdown().await;
}
