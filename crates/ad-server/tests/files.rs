//! File links, folder dialogs, the terminal and the git state, with a desktop that records.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use ad_server::desktop::has_terminal;
use common::{FakeDesktop, Folder, TOKEN, Window, offline, start_on};
use serde_json::json;

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

async fn window_on(
    folder: &Folder,
    desktop: Arc<FakeDesktop>,
) -> (ad_server::server::Running, Window) {
    let running = start_on(folder, "s", TOKEN, offline(), None, desktop).await;
    let window = Window::open(&running).await;
    (running, window)
}

fn calls(desktop: &FakeDesktop) -> Vec<String> {
    std::mem::take(&mut *desktop.calls.lock().unwrap())
}

#[tokio::test]
async fn references_are_found_and_programs_are_only_shown() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(work.join("src")).unwrap();
    std::fs::write(work.join("src/a.ts"), "x").unwrap();
    std::fs::write(work.join("run.ps1"), "x").unwrap();
    let desktop = Arc::new(FakeDesktop {
        background: true,
        ..Default::default()
    });
    let (running, mut window) = window_on(&folder, desktop.clone()).await;
    let workspace = text(&work);

    let refs = json!([
        "src/a.ts:12",
        "src/none.ts",
        "\\\\server\\share\\x",
        3,
        "src"
    ]);
    let found = window
        .ok("file.stat", json!({ "refs": refs, "workspace": workspace }))
        .await;
    let a = work.join("src").join("a.ts");
    assert_eq!(
        found["files"],
        json!({
            "src/a.ts:12": { "file": text(&a), "line": 12, "directory": false },
            "src/none.ts": null,
            "\\\\server\\share\\x": null,
            "src": { "file": text(&work.join("src")), "line": null, "directory": true },
        })
    );

    let open = |reference: &str, how: &str| json!({ "ref": reference, "workspace": workspace, "how": how });
    let opened = window.ok("file.open", open("src/a.ts:12", "open")).await;
    assert_eq!(
        opened,
        json!({ "file": text(&a), "revealed": false, "background": true })
    );
    // A script is shown in its folder instead of being run; a folder opens.
    let script = window.ok("file.open", open("run.ps1", "open")).await;
    assert_eq!(script["revealed"], true);
    window.ok("file.open", open("src", "open")).await;
    window.ok("file.open", open("src/a.ts", "reveal")).await;
    assert_eq!(
        calls(&desktop),
        [
            format!("Open {}", text(&a)),
            format!("Reveal {}", text(&work.join("run.ps1"))),
            format!("Open {}", text(&work.join("src"))),
            format!("Reveal {}", text(&a)),
        ]
    );

    let refused = window.request("file.open", open("src/a.ts", "run")).await;
    assert_eq!(refused.unwrap_err(), "不明な開き方です");
    let missing = window.request("file.open", open("no.txt", "open")).await;
    assert_eq!(missing.unwrap_err(), "ファイルが見つかりません: no.txt");
    assert!(calls(&desktop).is_empty());
    running.stop().await.unwrap();
}

#[tokio::test]
async fn folders_are_chosen_and_terminals_opened() {
    let folder = Folder::new();
    let project = folder.0.join("projects").join("one");
    std::fs::create_dir_all(&project).unwrap();
    let desktop = Arc::new(FakeDesktop::default());
    let (running, mut window) = window_on(&folder, desktop.clone()).await;

    // Cancelled: nothing is added.
    assert_eq!(
        window.ok("workspace.pick", json!({})).await,
        json!({ "path": null })
    );
    *desktop.picked.lock().unwrap() = Some(text(&project));
    assert_eq!(
        window.ok("folder.pick", json!({})).await,
        json!({ "path": text(&project) })
    );
    let state = window.ok("state.get", json!({})).await;
    assert_eq!(state["settings"]["workspaces"], json!([]));
    assert_eq!(
        window.ok("workspace.pick", json!({})).await,
        json!({ "path": text(&project) })
    );
    let state = window.ok("state.get", json!({})).await;
    assert_eq!(state["settings"]["workspaces"], json!([text(&project)]));
    window.ok("folder.pick", json!({})).await;
    let seen = calls(&desktop);
    let beside = format!("from {}", project.parent().unwrap().display());
    assert!(
        seen[0].starts_with("pick ワークスペースにするフォルダーを選択 from "),
        "{seen:?}"
    );
    assert!(
        seen[1].starts_with("pick ソースフォルダーを選択 from "),
        "{seen:?}"
    );
    // The next dialog starts beside the project just added.
    assert!(seen[3].ends_with(&beside), "{seen:?}");

    assert_eq!(state["openTargets"]["terminal"], has_terminal());
    let other = window
        .request(
            "workspace.open",
            json!({ "path": text(&project), "target": "editor" }),
        )
        .await;
    assert_eq!(other.unwrap_err(), "この環境では開けません");
    if has_terminal() {
        let missing = window
            .request(
                "workspace.open",
                json!({ "path": "relative", "target": "terminal" }),
            )
            .await;
        assert_eq!(missing.unwrap_err(), "フォルダが見つかりません: relative");
        window
            .ok(
                "workspace.open",
                json!({ "path": text(&project), "target": "terminal" }),
            )
            .await;
        assert_eq!(calls(&desktop), [format!("terminal {}", text(&project))]);
    }
    running.stop().await.unwrap();
}

/// A git command that no configuration of this PC touches.
fn git(dir: &Path, arguments: &[&str]) {
    let empty = dir.parent().unwrap().join("gitconfig");
    std::fs::write(&empty, "").unwrap();
    let status = Command::new("git")
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(arguments)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", &empty)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {arguments:?}");
}

#[tokio::test]
async fn the_branch_and_changes_of_a_repository_are_read() {
    let folder = Folder::new();
    let repository = folder.0.join("repository");
    std::fs::create_dir_all(&repository).unwrap();
    git(&repository, &["init", "--quiet", "--initial-branch=trunk"]);
    git(
        &repository,
        &["commit", "--quiet", "--allow-empty", "-m", "first"],
    );
    std::fs::write(repository.join("new.txt"), "x").unwrap();
    let (running, mut window) = window_on(&folder, Default::default()).await;

    let found = window
        .ok("workspace.git", json!({ "path": text(&repository) }))
        .await;
    assert_eq!(found, json!({ "git": { "branch": "trunk", "changes": 1 } }));
    for params in [json!({ "path": "" }), json!({})] {
        let none = window.ok("workspace.git", params).await;
        assert_eq!(none, json!({ "git": null }));
    }
    running.stop().await.unwrap();
}
