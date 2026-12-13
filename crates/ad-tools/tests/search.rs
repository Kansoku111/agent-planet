mod common;

use std::time::{Duration, SystemTime};

use ad_core::{CancellationToken, Tool};
use ad_tools::{GlobTool, GrepTool};
use common::*;
use serde_json::{Value, json};

/// A path as the tools print it on this platform.
fn native(path: &str) -> String {
    path.replace('/', std::path::MAIN_SEPARATOR_STR)
}

async fn glob(ws: &Workspace, arguments: Value) -> Vec<String> {
    let output = ws.run(&GlobTool, arguments).await;
    let text = ok(&output);
    if text == "No files found" {
        return Vec::new();
    }
    let mut paths: Vec<String> = text.lines().map(str::to_string).collect();
    paths.sort();
    paths
}

fn expect(paths: &[&str]) -> Vec<String> {
    let mut paths: Vec<String> = paths.iter().map(|path| native(path)).collect();
    paths.sort();
    paths
}

fn tree() -> Workspace {
    let ws = Workspace::new();
    ws.file("main.ts", "");
    ws.file("src/app.ts", "");
    ws.file("src/components/button.tsx", "");
    ws.file("src/components/list.ts", "");
    ws.file("node_modules/pkg/index.ts", "");
    ws.file(".env.ts", "");
    ws.file(".git/hooks/sample.ts", "");
    ws.file(".gitignore", "node_modules/\n");
    ws
}

#[tokio::test]
async fn glob_includes_hidden_and_ignored_files_but_not_vcs_stores() {
    let ws = tree();
    assert_eq!(
        glob(&ws, json!({ "pattern": "*.ts" })).await,
        expect(&[
            ".env.ts",
            "main.ts",
            "node_modules/pkg/index.ts",
            "src/app.ts",
            "src/components/list.ts"
        ])
    );
    // Searching inside a VCS store directly still lists nothing from it.
    assert!(
        glob(&ws, json!({ "pattern": "*", "path": ".git" }))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn glob_anchors_patterns_with_a_separator() {
    let ws = tree();
    assert_eq!(
        glob(&ws, json!({ "pattern": "src/*.ts" })).await,
        expect(&["src/app.ts"])
    );
    assert_eq!(
        glob(&ws, json!({ "pattern": "src/**/*.{ts,tsx}" })).await,
        expect(&[
            "src/app.ts",
            "src/components/button.tsx",
            "src/components/list.ts"
        ])
    );
    assert_eq!(
        glob(&ws, json!({ "pattern": "**/components/*.tsx" })).await,
        expect(&["src/components/button.tsx"])
    );
    // The literal prefix is matched with the same case sensitivity as the glob.
    assert!(glob(&ws, json!({ "pattern": "SRC/*.ts" })).await.is_empty());
    assert!(
        glob(&ws, json!({ "pattern": "nowhere/*.ts" }))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn glob_with_a_path_prints_workspace_relative_results() {
    let ws = tree();
    assert_eq!(
        glob(&ws, json!({ "pattern": "*.ts", "path": "src" })).await,
        expect(&["src/app.ts", "src/components/list.ts"])
    );
    // Anchored at the workspace, as ripgrep did …
    assert_eq!(
        glob(&ws, json!({ "pattern": "src/*.ts", "path": "src" })).await,
        expect(&["src/app.ts"])
    );
    // … and at the search path when that would otherwise find nothing.
    assert_eq!(
        glob(&ws, json!({ "pattern": "components/*.tsx", "path": "src" })).await,
        expect(&["src/components/button.tsx"])
    );
    let absolute = ws.cwd.join("src").join("components");
    assert_eq!(
        glob(&ws, json!({ "pattern": "*.tsx", "path": absolute })).await,
        expect(&["src/components/button.tsx"])
    );
}

#[tokio::test]
async fn glob_outside_the_workspace_prints_absolute_paths() {
    let ws = Workspace::new();
    std::fs::write(ws.outside.join("far.md"), "").unwrap();
    let found = glob(&ws, json!({ "pattern": "*.md", "path": "../outside" })).await;
    assert_eq!(found, [ws.outside.join("far.md").display().to_string()]);
}

#[tokio::test]
async fn glob_orders_by_modification_time_and_caps_the_page() {
    let ws = Workspace::new();
    let base = SystemTime::now() - Duration::from_secs(10_000);
    for index in 0..130u64 {
        let path = ws.file(&format!("f{index:03}.log"), "");
        // Later names are older, so name order and time order differ.
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(base + Duration::from_secs(1000 - index))
            .unwrap();
    }
    let output = ws.run(&GlobTool, json!({ "pattern": "*.log" })).await;
    let lines: Vec<&str> = ok(&output).lines().collect();
    assert_eq!(&lines[..3], ["f129.log", "f128.log", "f127.log"]);
    assert_eq!(lines[99], "f030.log");
    assert_eq!(
        lines[101],
        "(Showing 100 of 130 paths. The complete result could not be saved; narrow pattern or path to see more.)"
    );
    let details = output.details.unwrap();
    assert_eq!(details["shape"], "paths");
    assert_eq!(details["total"], 130);
    assert_eq!(details["truncated"], true);
    assert_eq!(details["paths"].as_array().unwrap().len(), 100);
}

#[tokio::test]
async fn glob_reports_bad_input() {
    let ws = Workspace::new();
    let missing = ws
        .run(&GlobTool, json!({ "pattern": "*", "path": "nope" }))
        .await;
    assert!(
        err(&missing).starts_with("Error: glob search failed:"),
        "{}",
        text(&missing)
    );
    let broken = ws.run(&GlobTool, json!({ "pattern": "a{" })).await;
    assert!(
        err(&broken).starts_with("Error: glob pattern rejected by ripgrep:"),
        "{}",
        text(&broken)
    );
    let blank = ws.run(&GlobTool, json!({ "pattern": " " })).await;
    assert_eq!(
        err(&blank),
        "Error: invalid arguments: pattern must be a non-empty string"
    );
}

#[tokio::test]
async fn grep_groups_matches_by_file() {
    let ws = Workspace::new();
    ws.file("b/two.txt", "needle\r\nhay\r\n  needle again\r\n");
    ws.file("a.txt", "hay\nneedle\n");
    let output = ws.run(&GrepTool, json!({ "pattern": "need.e" })).await;
    assert_eq!(
        ok(&output),
        format!(
            "Found 3 matches\n\na.txt\nLine 2: needle\n\n{}\nLine 1: needle\nLine 3:   needle again",
            native("b/two.txt")
        )
    );
    let details = output.details.unwrap();
    assert_eq!(details["shape"], "matches");
    assert_eq!(details["total"], 3);
    assert_eq!(details["files"][0]["path"], "a.txt");
    assert_eq!(
        details["files"][0]["matches"][0],
        json!({ "lineNumber": 2, "line": "needle" })
    );

    let one = ws
        .run(&GrepTool, json!({ "pattern": "again$", "path": "b" }))
        .await;
    // `$` sits before the LF only, so a CRLF line needs `\r?$`, as with ripgrep.
    assert_eq!(ok(&one), "No matches found");
    let one = ws
        .run(&GrepTool, json!({ "pattern": "again\\r?$", "path": "b" }))
        .await;
    assert_eq!(
        ok(&one),
        format!(
            "Found 1 match\n\n{}\nLine 3:   needle again",
            native("b/two.txt")
        )
    );
}

#[tokio::test]
async fn grep_follows_ripgrep_rules_for_what_it_skips() {
    let ws = Workspace::new();
    std::fs::create_dir(ws.cwd.join(".git")).unwrap();
    ws.file(".gitignore", "ignored/\n*.gen.js\n");
    ws.file(".ignore", "skipped.txt\n");
    ws.file(".rgignore", "rg-only.txt\n");
    ws.file("ignored/a.txt", "needle");
    ws.file("code.gen.js", "needle");
    ws.file("skipped.txt", "needle");
    ws.file("rg-only.txt", "needle");
    ws.file(".hidden.txt", "needle");
    ws.file("data.bin", b"needle\0\x01\x02");
    ws.file("seen.txt", "needle");
    let output = ws.run(&GrepTool, json!({ "pattern": "needle" })).await;
    assert_eq!(ok(&output), "Found 1 match\n\nseen.txt\nLine 1: needle");

    // An include glob overrides ignore rules for files, as `rg --glob` does,
    // but does not open an ignored folder.
    let included = ws
        .run(&GrepTool, json!({ "pattern": "needle", "include": "*.js" }))
        .await;
    assert_eq!(
        ok(&included),
        "Found 1 match\n\ncode.gen.js\nLine 1: needle"
    );
    let text_only = ws
        .run(
            &GrepTool,
            json!({ "pattern": "needle", "include": "{seen,a}.txt" }),
        )
        .await;
    assert_eq!(ok(&text_only), "Found 1 match\n\nseen.txt\nLine 1: needle");

    // A file named directly is searched whatever the rules say.
    let direct = ws
        .run(
            &GrepTool,
            json!({ "pattern": "needle", "path": "ignored/a.txt" }),
        )
        .await;
    assert_eq!(
        ok(&direct),
        format!(
            "Found 1 match\n\n{}\nLine 1: needle",
            native("ignored/a.txt")
        )
    );
    let hidden = ws
        .run(
            &GrepTool,
            json!({ "pattern": "needle", "path": ".hidden.txt", "include": "" }),
        )
        .await;
    assert!(ok(&hidden).starts_with("Found 1 match"));
}

#[tokio::test]
async fn grep_reads_utf16_and_marks_what_it_cannot_show() {
    let ws = Workspace::new();
    let utf16: Vec<u8> = [0xff, 0xfe]
        .into_iter()
        .chain(
            "alpha\r\nneedle ü\r\n"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        )
        .collect();
    ws.file("wide.txt", utf16);
    ws.file("latin1.txt", b"needle caf\xe9\n");
    ws.file("long.txt", format!("needle {}\n", "é".repeat(3000)));
    let output = ws.run(&GrepTool, json!({ "pattern": "needle" })).await;
    let found = ok(&output);
    assert!(found.contains("wide.txt\nLine 2: needle ü"), "{found}");
    assert!(
        found.contains("latin1.txt\nLine 1: (line is not valid UTF-8)"),
        "{found}"
    );
    let long = found
        .lines()
        .find(|line| line.ends_with("(line truncated)"))
        .unwrap();
    assert!(long.len() < 2040, "{}", long.len());
}

#[tokio::test]
async fn grep_caps_the_page_and_then_the_search() {
    let ws = Workspace::new();
    ws.file("many.txt", "hit\n".repeat(300));
    let output = ws.run(&GrepTool, json!({ "pattern": "hit" })).await;
    let found = ok(&output);
    assert!(found.starts_with("Found 250 of 300 matches\n\nmany.txt\nLine 1: hit\n"));
    assert!(found.ends_with("Line 250: hit\n\n(The complete result could not be saved; narrow pattern, path, or include to see more.)"));
    let details = output.details.unwrap();
    assert_eq!(details["total"], 300);
    assert!(
        details["archiveText"]
            .as_str()
            .unwrap()
            .contains("Line 300: hit")
    );

    for index in 0..8 {
        ws.file(&format!("flood{index}.txt"), "hit\n".repeat(2000));
    }
    let flooded = ws.run(&GrepTool, json!({ "pattern": "hit" })).await;
    let found = ok(&flooded);
    assert!(
        found.starts_with("Partial search: output limit reached;"),
        "{}",
        &found[..200]
    );
    assert!(found.contains("Showing 250 retained matches."));
    assert!(found.matches("Line ").count() == 250);
    let details = flooded.details.unwrap();
    assert_eq!(details["partial"], true);
    assert!(
        details["archiveText"]
            .as_str()
            .unwrap()
            .starts_with("Partial search:")
    );
}

#[tokio::test]
async fn grep_reports_bad_input() {
    let ws = Workspace::new();
    let regex = ws.run(&GrepTool, json!({ "pattern": "(" })).await;
    assert!(
        err(&regex).starts_with("Error: grep pattern rejected by ripgrep:"),
        "{}",
        text(&regex)
    );
    let newline = ws.run(&GrepTool, json!({ "pattern": "a\\nb" })).await;
    assert!(
        err(&newline).starts_with("Error: grep pattern rejected by ripgrep:"),
        "{}",
        text(&newline)
    );
    for include in ["!*.js", "*.js,*.ts", "  "] {
        let output = ws
            .run(&GrepTool, json!({ "pattern": "a", "include": include }))
            .await;
        assert!(
            err(&output).starts_with("Error: invalid arguments: include"),
            "{include}"
        );
    }
    let empty = ws.run(&GrepTool, json!({ "pattern": "" })).await;
    assert_eq!(
        err(&empty),
        "Error: invalid arguments: pattern must be a non-empty string"
    );
    // Whitespace is a real pattern.
    assert_eq!(
        ok(&ws.run(&GrepTool, json!({ "pattern": " " })).await),
        "No matches found"
    );
    let missing = ws
        .run(&GrepTool, json!({ "pattern": "a", "path": "nope" }))
        .await;
    assert!(err(&missing).starts_with("Error: grep search failed:"));
}

#[tokio::test]
async fn searches_stop_when_cancelled() {
    let ws = Workspace::new();
    ws.file("a.txt", "x");
    let cancel = CancellationToken::new();
    cancel.cancel();
    let ctx = ws.ctx(ad_core::PermissionMode::ReadOnly);
    for (tool, arguments) in [
        (&GlobTool as &dyn Tool, json!({ "pattern": "*" })),
        (&GrepTool, json!({ "pattern": "x" })),
    ] {
        let output = tool
            .execute("call", arguments, &ctx, cancel.clone(), None)
            .await;
        assert_eq!(err(&output), "Error: tool call aborted");
    }
}
