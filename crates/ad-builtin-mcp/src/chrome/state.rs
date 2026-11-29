//! The debugging port of the shared Chrome, remembered in one small JSON file (the old
//! chrome-state.js).

use std::io::Write as _;
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;

use anyhow::Context as _;
use serde_json::{Map, Value};

/// The state file's content; a missing or unreadable file counts as empty.
fn read(file: &Path) -> Map<String, Value> {
    std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn stored(state: &Map<String, Value>) -> Option<u16> {
    state
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port > 0)
}

/// A port that is free right now.
fn free_port() -> anyhow::Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("no free port")?;
    Ok(listener.local_addr()?.port())
}

/// The port the shared Chrome uses; chosen once and remembered. Sessions start together,
/// so choosing it is done under a file lock: the later session sees the port the first
/// one stored, and both point at the same Chrome. The file is replaced whole, so no
/// session reads a half-written state. Blocks.
pub fn debug_port(file: &Path) -> anyhow::Result<u16> {
    if let Some(port) = stored(&read(file)) {
        return Ok(port);
    }
    let folder = file.parent().context("no parent folder")?;
    std::fs::create_dir_all(folder)
        .with_context(|| format!("cannot create {}", folder.display()))?;
    let mut lock_name = file.as_os_str().to_owned();
    lock_name.push(".lock");
    // The lock file stays: removing it could let two processes lock different files.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_name)
        .context("cannot open the browser state lock")?;
    lock.lock().context("cannot lock the browser state")?;
    let mut state = read(file);
    if let Some(port) = stored(&state) {
        return Ok(port);
    }
    let port = free_port()?;
    state.insert("port".into(), port.into());
    let temporary = file.with_extension(format!("{}.tmp", std::process::id()));
    let written = std::fs::File::create(&temporary).and_then(|mut out| {
        out.write_all(format!("{}\n", Value::Object(state)).as_bytes())?;
        out.sync_all()
    });
    if let Err(error) = written.and_then(|()| std::fs::rename(&temporary, file)) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("cannot write {}", file.display()));
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> std::path::PathBuf {
        let folder = std::env::temp_dir().join(format!("ad-chrome-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn a_stored_port_is_reused_without_rewriting_the_file() {
        let dir = folder("stored");
        let file = dir.join("chrome-tool.json");
        let written = "{\n  \"port\": 45678,\n  \"note\": \"kept\"\n}\n";
        std::fs::write(&file, written).unwrap();
        assert_eq!(debug_port(&file).unwrap(), 45678);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), written);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn callers_that_start_together_take_one_port() {
        let dir = folder("race");
        let file = dir.join("chrome-tool.json");
        let barrier = std::sync::Barrier::new(8);
        let ports: Vec<u16> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        debug_port(&file).unwrap()
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(ports.iter().all(|port| *port == ports[0]), "{ports:?}");
        assert_eq!(stored(&read(&file)), Some(ports[0]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unreadable_state_file_is_replaced() {
        let dir = folder("broken");
        let file = dir.join("chrome-tool.json");
        std::fs::write(&file, "{\"port\":").unwrap();
        let port = debug_port(&file).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(saved, serde_json::json!({ "port": port }));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
