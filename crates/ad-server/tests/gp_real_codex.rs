//! The bundled codex takes what `codex_mcp_entry` builds: it reaches the app's own MCP server
//! with its token and starts a stdio one. A CODEX_HOME and user folders of their own, no
//! sign-in, and no request goes to a model.
//!
//! Ignored by default (it needs `npm install` and starts the real program):
//! `cargo test -p ad-server --test integration gp_real_codex:: -- --ignored --nocapture`

mod common;

use std::sync::Arc;

use ad_builtin_mcp::{ServerSpec, Transport};
use ad_codex::server::{AppServer, Options, Silent};
use ad_codex::{Program, home, install};
use ad_server::gp::{codex_mcp_entry, grant_image_server};
use common::{Folder, TOKEN, serve};
use serde_json::{Value, json};

/// `value` as TOML, for a `-c` argument. A JSON string, number or boolean reads the same.
fn toml(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let fields: Vec<String> = map
                .iter()
                .map(|(key, value)| format!("{} = {}", json!(key), toml(value)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(toml).collect();
            format!("[{}]", items.join(", "))
        }
        other => other.to_string(),
    }
}

#[test]
#[ignore = "starts the real bundled codex"]
fn the_bundled_codex_reaches_the_servers_of_its_entries() {
    let folder = Folder::new();
    let user = folder.0.join("codex-user");
    let work = folder.0.join("work");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    // Before any other thread exists: the user's own folders must not be read.
    for name in ["USERPROFILE", "HOME", "APPDATA", "LOCALAPPDATA"] {
        // SAFETY: this is the only test of this binary, and no thread has started yet.
        unsafe { std::env::set_var(name, &user) };
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let running = serve(&folder, "s", TOKEN).await;
        let app = running.app.clone();
        // The history server lists its tools only while its switch is on.
        app.backend
            .settings
            .mutate(|settings| {
                settings.history_tool = true;
                Ok(())
            })
            .unwrap();
        let (grant, images) = grant_image_server(&app, work.clone()).unwrap().unwrap();
        let text = |path: &std::path::Path| path.to_string_lossy().into_owned();
        let history = ServerSpec::new(
            "history",
            Transport::Stdio {
                command: env!("CARGO_BIN_EXE_ad-server").into(),
                args: [
                    "mcp",
                    "history",
                    "--home",
                    &text(&folder.paths().home),
                    "--workspace",
                    &text(&work),
                ]
                .map(str::to_string)
                .to_vec(),
                env: Default::default(),
            },
        );

        let mut program: Program = install::resolve(None, &install::default_roots()).unwrap();
        for spec in [&images, &history] {
            let entry = toml(&codex_mcp_entry(spec));
            program
                .args
                .extend(["-c".into(), format!("mcp_servers.{}={entry}", spec.name)]);
        }
        let server = AppServer::new(
            Options {
                runtime: home::Runtime::Work,
                home: folder.0.join("codex-home"),
                work_cwd: work.clone(),
                program: Arc::new(move || Ok(program.clone())),
                idle: ad_codex::server::IDLE_AFTER,
                request_timeout: ad_codex::server::REQUEST_TIMEOUT,
            },
            Arc::new(Silent),
        );
        let lease = server.lease().await.unwrap();
        let listed = server
            .request("mcpServerStatus/list", json!({}))
            .await
            .unwrap();
        drop(lease);
        server.close().await;
        app.builtin_mcp.http.revoke(&grant.id);
        running.stop().await.unwrap();

        let tools = |name: &str| -> Vec<String> {
            let found = listed["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|server| server["name"] == name)
                .unwrap_or_else(|| panic!("no server {name}: {listed}"));
            let mut names: Vec<String> = found["tools"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            names.sort();
            println!("{name}: {names:?} error={}", found["toolsError"]);
            names
        };
        assert_eq!(tools("imagegen"), ["generate_image"]);
        assert_eq!(tools("history"), ["read", "search"]);
    });
    assert!(!folder.0.join("codex-home").join("auth.json").exists());
}
