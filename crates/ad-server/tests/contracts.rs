//! The recorded exchanges of web/tests/contracts/<request>.json, replayed against a fresh server:
//! each reply must equal the recorded one, and web/tests/contracts.test.mjs type-checks the
//! recordings against the UI's shapes (web/src/rpc-methods.ts). A reply that changes shape fails
//! here until it is recorded again, and then there until the UI's types follow.
//!
//! After a deliberate change, record the new replies and read the diff:
//! `UPDATE_CONTRACTS=1 cargo test -p ad-server --test integration contracts::`.

mod common;

use std::path::{Path, PathBuf};

use common::{Folder, TOKEN, Window, serve};
use serde_json::{Value, json};

fn recordings() -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/tests/contracts");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    files
}

/// The reply with the test's data folder written `<temp>`, in keys and text alike: it differs on
/// each run and names the user.
fn without_folder(value: Value, folder: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace(folder, "<temp>")),
        Value::Array(list) => Value::Array(
            list.into_iter()
                .map(|item| without_folder(item, folder))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| (key.replace(folder, "<temp>"), without_folder(item, folder)))
                .collect(),
        ),
        other => other,
    }
}

/// Where `now` differs from `recorded`, as JSON paths (at most 20).
fn differences(recorded: &Value, now: &Value, at: &str, found: &mut Vec<String>) {
    if found.len() >= 20 || recorded == now {
        return;
    }
    match (recorded, now) {
        (Value::Object(old), Value::Object(new)) => {
            let mut keys: Vec<&String> = old.keys().chain(new.keys()).collect();
            keys.sort();
            keys.dedup();
            for key in keys {
                let (old, new) = (&old.get(key), &new.get(key));
                match (old, new) {
                    (Some(old), Some(new)) => differences(old, new, &format!("{at}.{key}"), found),
                    _ => found.push(format!("{at}.{key}: {old:?} -> {new:?}")),
                }
            }
        }
        (Value::Array(old), Value::Array(new)) if old.len() == new.len() => {
            for (index, (old, new)) in old.iter().zip(new).enumerate() {
                differences(old, new, &format!("{at}[{index}]"), found);
            }
        }
        _ => found.push(format!("{at}: {recorded} -> {now}")),
    }
}

#[tokio::test]
async fn each_recorded_reply_is_what_the_server_sends() {
    let update = std::env::var_os("UPDATE_CONTRACTS").is_some();
    let files = recordings();
    assert!(!files.is_empty(), "no recordings in web/tests/contracts");
    let mut stale = Vec::new();
    for path in files {
        let method = path.file_stem().unwrap().to_string_lossy().into_owned();
        let mut recording: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        // A server of its own for each, so that no request changes what the next one sees.
        let folder = Folder::new();
        // My PC's tint is picked from its path, which is random here: saved as none beforehand.
        let paths = folder.paths();
        std::fs::create_dir_all(&paths.home).unwrap();
        let saved = json!({ "projectColors": { paths.my_pc.to_string_lossy(): -1 } });
        std::fs::write(paths.home.join("settings.json"), saved.to_string()).unwrap();
        let running = serve(&folder, "contracts", TOKEN).await;
        let mut window = Window::open(&running).await;
        let reply = window
            .request(&method, recording["params"].clone())
            .await
            .unwrap_or_else(|error| panic!("{method}: {error}"));
        running.stop().await.unwrap();
        let reply = without_folder(reply, &folder.0.to_string_lossy());
        if reply == recording["result"] {
            continue;
        }
        if update {
            recording["result"] = reply;
            let text = serde_json::to_string_pretty(&recording).unwrap() + "\n";
            std::fs::write(&path, text).unwrap();
            continue;
        }
        let mut found = Vec::new();
        differences(&recording["result"], &reply, "result", &mut found);
        stale.push(format!("{method}:\n  {}", found.join("\n  ")));
    }
    assert!(
        stale.is_empty(),
        "replies differ from web/tests/contracts (UPDATE_CONTRACTS=1 records them):\n{}",
        stale.join("\n")
    );
}
