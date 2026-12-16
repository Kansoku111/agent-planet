//! Every integration test of ad-server, in one test binary. Each tests/*.rs used to be a binary
//! of its own that linked the whole server (on Windows about 50 MB with a 200 MB .pdb), so a
//! change relinked all of them and the target folder grew by gigabytes a build. Cargo.toml turns
//! off autotests; `every_test_file_is_listed` fails for a new file that is not added here, since it
//! would never run, unless Cargo.toml gives it a [[test]] of its own (gp_real_codex, which changes
//! the process's environment). A file's tests: `cargo test -p ad-server --test integration <file>::`
//! (a filter on test names, so `tasks::` takes `agy_tasks::` too).
//!
//! `#[path]` keeps each file's own `mod common;` resolving to tests/common, so the files still
//! read as they did on their own. Each loads its own copy of tests/common; that is cheap, and a
//! shared one would need every file changed and every new one written differently.
#![allow(clippy::duplicate_mod)]

#[path = "accounts.rs"]
mod accounts;
#[path = "agy_tasks.rs"]
mod agy_tasks;
#[path = "bridge.rs"]
mod bridge;
#[path = "claude.rs"]
mod claude;
#[path = "context_limits.rs"]
mod context_limits;
#[path = "contracts.rs"]
mod contracts;
#[path = "custom_models.rs"]
mod custom_models;
#[path = "files.rs"]
mod files;
#[path = "gp.rs"]
mod gp;
#[path = "key_checks.rs"]
mod key_checks;
#[path = "local_llm.rs"]
mod local_llm;
#[path = "mcp.rs"]
mod mcp;
#[path = "ops_models.rs"]
mod ops_models;
#[path = "ops_remote.rs"]
mod ops_remote;
#[path = "ops_restart.rs"]
mod ops_restart;
#[path = "ops_update.rs"]
mod ops_update;
#[path = "ops_usage.rs"]
mod ops_usage;
#[path = "presets.rs"]
mod presets;
#[path = "ptc.rs"]
mod ptc;
#[path = "server.rs"]
mod server;
#[path = "side_chat.rs"]
mod side_chat;
#[path = "side_copies.rs"]
mod side_copies;
#[path = "skill_translate.rs"]
mod skill_translate;
#[path = "subagents.rs"]
mod subagents;
#[path = "tasks.rs"]
mod tasks;
#[path = "teams.rs"]
mod teams;
#[path = "web_search.rs"]
mod web_search;

#[test]
fn every_test_file_is_listed() {
    let listed = include_str!("integration.rs");
    let own = include_str!("../Cargo.toml");
    let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    for entry in std::fs::read_dir(tests).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if name.ends_with(".rs") && name != "integration.rs" {
            assert!(
                listed.contains(&format!("#[path = \"{name}\"]"))
                    || own.contains(&format!("path = \"tests/{name}\"")),
                "tests/{name} is not in tests/integration.rs, so it never runs"
            );
        }
    }
}
