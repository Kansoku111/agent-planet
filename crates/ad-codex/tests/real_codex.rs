//! The bundled codex executable itself: the handshake, the account, the model list and the
//! skills, with a CODEX_HOME and a user folder of their own and no sign-in. No request goes
//! to a model.
//!
//! Ignored by default (it needs `npm install` and starts the real program):
//! `cargo test -p ad-codex --test real_codex -- --ignored --nocapture`

mod common;

use ad_codex::server::{AppServer, Options, Silent};
use ad_codex::{input, install, models};
use common::Folder;
use serde_json::json;

#[test]
#[ignore = "starts the real bundled codex"]
fn the_bundled_codex_answers_the_handshake_and_the_model_list() {
    let folder = Folder::new();
    let user = folder.0.join("user");
    std::fs::create_dir_all(&user).unwrap();
    // Before any other thread exists: the user's own folders must not be read either.
    for name in ["USERPROFILE", "HOME", "APPDATA", "LOCALAPPDATA"] {
        // SAFETY: this is the only test of this binary, and no thread has started yet.
        unsafe { std::env::set_var(name, &user) };
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let program = install::resolve(None, &install::default_roots()).unwrap();
        for runtime in [
            ad_codex::home::Runtime::Account,
            ad_codex::home::Runtime::Work,
        ] {
            let chosen = program.clone();
            let server = AppServer::new(
                Options {
                    runtime,
                    home: folder.home().join("codex-home"),
                    work_cwd: folder.workspace(),
                    program: std::sync::Arc::new(move || Ok(chosen.clone())),
                    idle: ad_codex::server::IDLE_AFTER,
                    request_timeout: ad_codex::server::REQUEST_TIMEOUT,
                },
                std::sync::Arc::new(Silent),
            );
            let lease = server.lease().await.unwrap();
            let account = server
                .request("account/read", json!({ "refreshToken": false }))
                .await
                .unwrap();
            assert!(account["account"].is_null(), "no sign-in here");
            let listed = models::read_all(&server).await.unwrap();
            for model in &listed {
                println!(
                    "{runtime:?} model: {} efforts={:?} default={} fast={}",
                    model.id,
                    model.efforts,
                    model.default_effort,
                    model.fast.is_some()
                );
            }
            assert!(!listed.is_empty(), "{runtime:?}: no models");
            assert!(listed.iter().all(|model| !model.efforts.is_empty()));
            let skills = input::list_skills(&server, &folder.workspace().to_string_lossy())
                .await
                .unwrap();
            println!(
                "{runtime:?} skills: {:?}",
                skills.iter().map(|skill| &skill.name).collect::<Vec<_>>()
            );
            drop(lease);
            server.stop().await;
            assert!(!server.running());
        }
    });
    let codex_home = folder.home().join("codex-home");
    assert!(!codex_home.join("auth.json").exists());
    let left: Vec<_> = std::fs::read_dir(codex_home.join("runtime-state"))
        .map(|entries| entries.collect())
        .unwrap_or_default();
    println!("runtime-state left: {left:?}");
}
