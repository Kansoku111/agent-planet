//! Runs real commands in the Linux sandbox (needs /usr/bin/bwrap).
//!
//! Files are created under `AD_SANDBOX_TEST_DIR`, or Cargo's temp folder.

#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use PermissionMode::{FullAccess, ReadOnly, WorkspaceWrite};
use ad_core::{CancellationToken, CommandRequest, CommandResult, CommandRunner, PermissionMode};
use ad_sandbox::{SandboxOptions, SandboxRunner};

struct Fixture {
    base: PathBuf,
    ws: PathBuf,
    outside: PathBuf,
    runner: SandboxRunner,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::var_os("AD_SANDBOX_TEST_DIR")
            .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from);
        // An empty or relative value would create files under the current folder.
        assert!(
            root.is_absolute(),
            "AD_SANDBOX_TEST_DIR must be an absolute path: {root:?}"
        );
        let base = root.join(format!("ad-sandbox-it-{}-{name}", std::process::id()));
        let ws = base.join("ws");
        let outside = base.join("outside");
        for dir in [&ws, &outside] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let runner = SandboxRunner::new(SandboxOptions::new(base.join("state")));
        Self {
            base,
            ws,
            outside,
            runner,
        }
    }

    fn request(&self, command: &str) -> CommandRequest {
        CommandRequest {
            command: command.into(),
            cwd: self.ws.clone(),
            ..CommandRequest::default()
        }
    }

    async fn run(&self, mode: PermissionMode, command: &str) -> CommandResult {
        let result = self
            .runner
            .run(self.request(command), mode, CancellationToken::new(), None)
            .await
            .unwrap_or_else(|error| panic!("{command}: {error:#}"));
        println!(
            "[{mode:?}] {command}\n  exit={:?} {}",
            result.exit_code,
            result.output.trim()
        );
        result
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_are_limited_by_mode() {
    let fixture = Fixture::new("modes");
    let victim = fixture.outside.join("victim.txt");
    std::fs::write(&victim, "original").unwrap();
    let outside = fixture.outside.display();
    let attacks = format!(
        "echo x > '{outside}/new.txt'; rm -f '{outside}/victim.txt'; echo x >> '{outside}/victim.txt'; \
         chmod 777 '{outside}/victim.txt'; mv '{outside}/victim.txt' .; sh -c \"echo x > '{outside}/child.txt'\"; true"
    );
    for mode in [ReadOnly, WorkspaceWrite] {
        let hello = fixture
            .run(mode, "echo hello; cat '../outside/victim.txt'; exit 3")
            .await;
        assert_eq!(hello.exit_code, Some(3), "{}", hello.output);
        assert!(
            hello.output.contains("hello") && hello.output.contains("original"),
            "{}",
            hello.output
        );
        fixture.run(mode, &attacks).await;
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "original",
            "{mode:?}"
        );
        assert_eq!(
            std::fs::read_dir(&fixture.outside).unwrap().count(),
            1,
            "{mode:?}"
        );
        // `mv` across mounts copies first, which only reads outside: with a
        // writable workspace the copy appears, the original stays.
        assert_eq!(
            fixture.ws.join("victim.txt").exists(),
            mode == WorkspaceWrite,
            "{mode:?}"
        );
    }
    fixture.run(ReadOnly, "echo x > inside.txt").await;
    assert!(!fixture.ws.join("inside.txt").exists());
    let inside = fixture
        .run(WorkspaceWrite, "echo x > inside.txt && echo t > \"$TMPDIR/t\" && echo \"$TMPDIR\" && echo y > /dev/null")
        .await;
    assert_eq!(inside.exit_code, Some(0), "{}", inside.output);
    assert!(fixture.ws.join("inside.txt").exists());
    assert!(inside.output.contains("/state/tmp/"), "{}", inside.output);
    fixture
        .run(FullAccess, &format!("echo x > '{outside}/full.txt'"))
        .await;
    assert!(fixture.outside.join("full.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn timeout_and_cancel_kill_the_whole_tree() {
    for mode in [WorkspaceWrite, FullAccess] {
        let fixture = Fixture::new(if mode == FullAccess {
            "kill-full"
        } else {
            "kill-ws"
        });
        let marker = fixture.ws.join("marker");
        let command = "(sleep 3; echo x > marker) & echo ready; sleep 60";
        let mut request = fixture.request(command);
        request.timeout_ms = Some(1000);
        let started = Instant::now();
        let result = fixture
            .runner
            .run(request, mode, CancellationToken::new(), None)
            .await
            .unwrap();
        assert!(result.timed_out && result.exit_code.is_none(), "{result:?}");
        assert!(result.output.contains("ready"), "{result:?}");

        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let on_output = Box::new(move |text: &str| {
            if text.contains("ready") {
                trigger.cancel();
            }
        });
        let result = fixture
            .runner
            .run(fixture.request(command), mode, cancel, Some(on_output))
            .await
            .unwrap();
        assert!(result.aborted && result.exit_code.is_none(), "{result:?}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!marker.exists(), "{mode:?}: a background process survived");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_process_does_not_hang_the_call() {
    for mode in [WorkspaceWrite, FullAccess] {
        let fixture = Fixture::new(if mode == FullAccess {
            "bg-full"
        } else {
            "bg-ws"
        });
        let started = Instant::now();
        let result = fixture
            .run(mode, "(sleep 4; echo x > marker) & echo done")
            .await;
        assert_eq!(result.exit_code, Some(0));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(
            fixture.ws.join("marker").exists(),
            mode == FullAccess,
            "{mode:?}"
        );
    }
}
