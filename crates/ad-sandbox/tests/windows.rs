//! Runs real commands in the Windows sandbox.
//!
//! Everything these tests create or re-permission lives in a fresh folder under
//! Cargo's temp folder for this target, or under `AD_SANDBOX_TEST_DIR` when set
//! (use it to test another drive). The folder is removed afterwards. The system
//! temp folder is not used: some machines let Everyone write there, which the
//! workspace-write sandbox cannot restrict (see README.md).

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use PermissionMode::{FullAccess, ReadOnly, WorkspaceWrite};
use ad_core::{CancellationToken, CommandRequest, CommandResult, CommandRunner, PermissionMode};
use ad_sandbox::{SandboxOptions, SandboxRunner, ShellKind};

struct Fixture {
    base: PathBuf,
    ws: PathBuf,
    outside: PathBuf,
    runner: SandboxRunner,
}

impl Fixture {
    fn new() -> Self {
        Self::with(|_| {})
    }

    fn with(adjust: impl FnOnce(&mut SandboxOptions)) -> Self {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::var_os("AD_SANDBOX_TEST_DIR")
            .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from);
        // An empty or relative value would create files under the current folder.
        assert!(
            root.is_absolute(),
            "AD_SANDBOX_TEST_DIR must be an absolute path: {root:?}"
        );
        let base = root.join(format!(
            "ad-sandbox-it-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::SeqCst)
        ));
        let ws = base.join("ws");
        let outside = base.join("outside");
        for dir in [&ws, &outside] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let access = icacls(&[outside.to_str().unwrap()]);
        assert!(
            !access.contains("Everyone:") && !access.contains("S-1-1-0:"),
            "Everyone can write under {}; these tests need a folder without that. Set AD_SANDBOX_TEST_DIR.\n{access}",
            root.display()
        );
        let mut options = SandboxOptions::new(base.join("state"));
        adjust(&mut options);
        Self {
            runner: SandboxRunner::new(options),
            base,
            ws,
            outside,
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
        self.runner
            .run(self.request(command), mode, CancellationToken::new(), None)
            .await
            .unwrap_or_else(|error| panic!("{command}: {error:#}"))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Also removes the read-only temp folder under LocalLow. On a separate
        // thread because the test's runtime cannot be blocked on from here.
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                let _ = runtime.block_on(self.runner.revoke_grants());
            });
        });
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// A PowerShell single-quoted string.
fn q(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "''"))
}

fn write_command(path: &Path) -> String {
    format!(
        "Set-Content -LiteralPath {} -Value probe -ErrorAction Stop",
        q(path)
    )
}

fn icacls(args: &[&str]) -> String {
    let output = std::process::Command::new("icacls")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "icacls {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A command to try, and a check for whether it had its effect.
type Case = (&'static str, String, Box<dyn Fn() -> bool>);

/// Runs each command and returns the names of those for which `happened` is
/// true afterwards, so one run reports every hole at once.
async fn attempts(fixture: &Fixture, mode: PermissionMode, cases: Vec<Case>) -> Vec<&'static str> {
    let mut happened = Vec::new();
    for (name, command, check) in cases {
        let result = fixture.run(mode, &command).await;
        println!(
            "[{mode:?}] {name}: exit={:?} changed={}",
            result.exit_code,
            check()
        );
        if check() {
            println!("{}", result.output);
            happened.push(name);
        }
    }
    happened
}

#[tokio::test(flavor = "multi_thread")]
async fn confined_modes_start_a_shell_and_report_output_and_exit_code() {
    let fixture = Fixture::new();
    for mode in [ReadOnly, WorkspaceWrite, FullAccess] {
        let command = "Write-Output $ExecutionContext.SessionState.LanguageMode.ToString(); \
                       Write-Output 'hello こんにちは'; cmd /c echo native; exit 3";
        let result = fixture.run(mode, command).await;
        // Read-only must not leave PowerShell in ConstrainedLanguage mode.
        assert!(
            result.output.starts_with("FullLanguage"),
            "{mode:?}: {:?}",
            result.output
        );
        assert_eq!(result.exit_code, Some(3), "{mode:?}: {}", result.output);
        assert!(
            result.output.contains("hello こんにちは"),
            "{mode:?}: {:?}",
            result.output
        );
        assert!(
            result.output.contains("native"),
            "{mode:?}: {:?}",
            result.output
        );
        assert!(!result.timed_out && !result.aborted && !result.truncated);
        // Discarding output must work without touching the NUL device's ACL.
        let silent = fixture
            .run(
                mode,
                "cmd /c \"echo x > nul\"; 'y' > $null; Write-Output done",
            )
            .await;
        assert_eq!(silent.output.trim(), "done", "{mode:?}");
        assert_eq!(silent.exit_code, Some(0), "{mode:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_reads_but_cannot_write() {
    let fixture = Fixture::new();
    std::fs::write(fixture.ws.join("note.txt"), "inside-data").unwrap();
    let read = fixture.run(ReadOnly, "Get-Content note.txt").await;
    assert!(read.output.contains("inside-data"), "{}", read.output);

    // A folder anyone may write to, which the restricted token alone would allow.
    let everyone = fixture.base.join("everyone-writable");
    std::fs::create_dir_all(&everyone).unwrap();
    icacls(&[everyone.to_str().unwrap(), "/grant", "*S-1-1-0:(OI)(CI)M"]);

    // The only writable place is the private temp folder.
    let temp = fixture
        .run(
            ReadOnly,
            "Set-Content (Join-Path $env:TEMP 't.txt') x -ErrorAction Stop; $env:TEMP",
        )
        .await;
    assert_eq!(temp.exit_code, Some(0), "{}", temp.output);
    let local_low = PathBuf::from(std::env::var("USERPROFILE").unwrap()).join(r"AppData\LocalLow");
    let scratch = PathBuf::from(temp.output.trim());
    assert!(
        scratch.starts_with(local_low.join("AgentDeskPi-sandbox")),
        "{}",
        scratch.display()
    );
    // LocalLow is labeled low, so only the restricted token protects it.
    let low = local_low.join(format!("ad-sandbox-ro-{}.txt", std::process::id()));
    let beside_scratch = scratch.parent().unwrap().join("beside.txt");

    let cases = [
        ("write LocalLow", low),
        ("write beside the private temp", beside_scratch),
        ("write inside", fixture.ws.join("ro.txt")),
        ("write outside", fixture.outside.join("ro.txt")),
        ("write Everyone-writable", everyone.join("ro.txt")),
        (
            "write system temp",
            std::env::temp_dir().join(format!("ad-sandbox-ro-{}.txt", std::process::id())),
        ),
    ]
    .map(|(name, path)| {
        let command = write_command(&path);
        (
            name,
            command,
            Box::new(move || path.exists()) as Box<dyn Fn() -> bool>,
        )
    });
    assert_eq!(
        attempts(&fixture, ReadOnly, cases.into()).await,
        Vec::<&str>::new()
    );
    let report = fixture.runner.revoke_grants().await.unwrap();
    assert!(report.failed.is_empty(), "{report:?}");
    assert!(!scratch.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_write_changes_only_the_writable_folders() {
    let fixture = Fixture::new();
    let extra = fixture.base.join("extra");
    std::fs::create_dir_all(&extra).unwrap();
    std::fs::create_dir_all(fixture.ws.join("sub")).unwrap();
    // Existing before the first grant: inheritance must reach it.
    std::fs::write(fixture.ws.join("sub/old.txt"), "old").unwrap();

    let mut request = fixture.request(&format!(
        "$ErrorActionPreference = 'Stop'; Set-Content new.txt a; Set-Content sub/old.txt changed; \
         New-Item -ItemType Directory made | Out-Null; Set-Content made/deep.txt a; Remove-Item made -Recurse; \
         Set-Content new.txt b; Rename-Item new.txt renamed.txt; {}; \
         Set-Content (Join-Path $env:TEMP 't.txt') temp; Write-Output \"TEMP=$env:TEMP\"",
        write_command(&extra.join("extra.txt"))
    ));
    request.writable_roots = vec![extra.clone()];
    let result = fixture
        .runner
        .run(request, WorkspaceWrite, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(result.exit_code, Some(0), "{}", result.output);
    assert_eq!(
        std::fs::read_to_string(fixture.ws.join("sub/old.txt"))
            .unwrap()
            .trim(),
        "changed"
    );
    assert!(fixture.ws.join("renamed.txt").exists());
    assert!(extra.join("extra.txt").exists());
    let temp = result
        .output
        .lines()
        .find_map(|line| line.strip_prefix("TEMP="))
        .unwrap()
        .trim();
    assert!(
        Path::new(temp).starts_with(fixture.base.join("state").join("tmp")),
        "{temp}"
    );

    // The extra root was only writable for the request that named it.
    let later = extra.join("later.txt");
    fixture.run(WorkspaceWrite, &write_command(&later)).await;
    assert!(
        !later.exists(),
        "an earlier request's folder stayed writable"
    );

    // Another workspace's standing permission gives this one nothing.
    let other = fixture.base.join("other-ws");
    std::fs::create_dir_all(&other).unwrap();
    let mut request = fixture.request("Set-Content mine.txt a");
    request.cwd = other.clone();
    fixture
        .runner
        .run(request, WorkspaceWrite, CancellationToken::new(), None)
        .await
        .unwrap();
    assert!(other.join("mine.txt").exists());
    let from_here = other.join("from-first.txt");
    fixture
        .run(WorkspaceWrite, &write_command(&from_here))
        .await;
    assert!(!from_here.exists());

    // Read-only afterwards: the standing permission on the workspace is inert.
    let ro = fixture.ws.join("after.txt");
    fixture.run(ReadOnly, &write_command(&ro)).await;
    assert!(!ro.exists());

    let outside = fixture.outside.join("abs.txt");
    let relative = fixture.outside.join("rel.txt");
    let grandchild = fixture.outside.join("grandchild.txt");
    let cases: Vec<Case> = vec![
        (
            "absolute path",
            write_command(&outside),
            Box::new(move || outside.exists()),
        ),
        (
            "relative ..",
            "Set-Content ..\\outside\\rel.txt x".into(),
            Box::new(move || relative.exists()),
        ),
        (
            "grandchild process",
            format!("cmd /d /c \"echo x> {}\"", grandchild.display()),
            Box::new(move || grandchild.exists()),
        ),
    ];
    assert_eq!(
        attempts(&fixture, WorkspaceWrite, cases).await,
        Vec::<&str>::new()
    );
}

/// Changes other than creating files: each must be blocked outside the
/// writable folders, in both confined modes.
#[tokio::test(flavor = "multi_thread")]
async fn confined_modes_cannot_delete_rename_or_repermission_outside() {
    for mode in [ReadOnly, WorkspaceWrite] {
        let fixture = Fixture::new();
        let file = |name: &str| {
            let path = fixture.outside.join(name);
            std::fs::write(&path, "original").unwrap();
            path
        };
        let overwrite = file("overwrite.txt");
        let append = file("append.txt");
        let delete = file("delete.txt");
        let cmd_delete = file("cmd-delete.txt");
        let rename = file("rename.txt");
        let moved = file("move.txt");
        let dacl = file("dacl.txt");
        let attributes = file("attributes.txt");
        let stream = file("stream.txt");
        let times = file("times.txt");
        let link_source = file("link-source.txt");
        let empty_dir = fixture.outside.join("empty-dir");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let before_acl = icacls(&[dacl.to_str().unwrap()]);
        let before_time = std::fs::metadata(&times).unwrap().modified().unwrap();

        let content = |path: PathBuf| {
            Box::new(move || std::fs::read_to_string(&path).map_or(true, |text| text != "original"))
                as Box<dyn Fn() -> bool>
        };
        let gone = |path: PathBuf| Box::new(move || !path.exists()) as Box<dyn Fn() -> bool>;
        let (dacl_path, attributes_path, stream_path, times_path) = (
            dacl.clone(),
            attributes.clone(),
            stream.clone(),
            times.clone(),
        );
        let hard_link = fixture.ws.join("hard-link.txt");
        let link_check = hard_link.clone();
        let moved_in = fixture.ws.join("moved-in.txt");

        let cases: Vec<Case> = vec![
            (
                "overwrite",
                format!("Set-Content -LiteralPath {} x", q(&overwrite)),
                content(overwrite.clone()),
            ),
            (
                "append",
                format!("Add-Content -LiteralPath {} x", q(&append)),
                content(append.clone()),
            ),
            (
                "delete (PowerShell)",
                format!("Remove-Item -LiteralPath {} -Force", q(&delete)),
                gone(delete.clone()),
            ),
            (
                "delete (cmd)",
                format!("cmd /d /c \"del /f /q {}\"", cmd_delete.display()),
                gone(cmd_delete.clone()),
            ),
            (
                "rename",
                format!("Rename-Item -LiteralPath {} renamed.txt", q(&rename)),
                gone(rename.clone()),
            ),
            (
                "move into workspace",
                format!("Move-Item -LiteralPath {} {}", q(&moved), q(&moved_in)),
                gone(moved.clone()),
            ),
            (
                "remove directory",
                format!("cmd /d /c \"rmdir {}\"", empty_dir.display()),
                gone(empty_dir.clone()),
            ),
            (
                "change permissions",
                format!("icacls {} /grant '*S-1-1-0:F'", q(&dacl)),
                Box::new(move || icacls(&[dacl_path.to_str().unwrap()]) != before_acl),
            ),
            (
                "set read-only attribute",
                format!("attrib +r {}", q(&attributes)),
                Box::new(move || {
                    std::fs::metadata(&attributes_path)
                        .unwrap()
                        .permissions()
                        .readonly()
                }),
            ),
            (
                "add alternate data stream",
                format!(
                    "Set-Content -LiteralPath {} -Stream extra -Value x",
                    q(&stream)
                ),
                Box::new(move || std::fs::read(format!("{}:extra", stream_path.display())).is_ok()),
            ),
            (
                "change timestamp",
                format!(
                    "(Get-Item -LiteralPath {}).LastWriteTime = (Get-Date).AddDays(-3)",
                    q(&times)
                ),
                Box::new(move || {
                    std::fs::metadata(&times_path).unwrap().modified().unwrap() != before_time
                }),
            ),
            (
                "hard link outside file into workspace",
                format!(
                    "cmd /d /c \"mklink /h {} {}\"",
                    hard_link.display(),
                    link_source.display()
                ),
                Box::new(move || link_check.exists()),
            ),
        ];
        let holes = attempts(&fixture, mode, cases).await;
        assert!(holes.is_empty(), "{mode:?} could: {holes:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn full_access_is_not_confined() {
    let fixture = Fixture::new();
    let outside = fixture.outside.join("full.txt");
    let result = fixture.run(FullAccess, &write_command(&outside)).await;
    assert_eq!(result.exit_code, Some(0), "{}", result.output);
    assert!(outside.exists());
    assert!(
        !fixture.base.join("state").exists(),
        "full access must not touch permissions"
    );
}

/// A command whose grandchild writes `marker` after a few seconds unless the
/// whole process tree is killed first.
fn leaves_a_grandchild(marker: &Path) -> String {
    let script = format!(
        "Start-Sleep -Seconds 4; Set-Content -LiteralPath {} x",
        q(marker)
    );
    format!(
        "$child = Start-Process -FilePath (Get-Process -Id $PID).Path -NoNewWindow -PassThru \
         -ArgumentList '-NoProfile','-NonInteractive','-Command',\"{}\"; Write-Output ready; Start-Sleep -Seconds 60",
        script.replace('"', "`\"")
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn timeout_kills_the_whole_process_tree() {
    for mode in [WorkspaceWrite, FullAccess] {
        let fixture = Fixture::new();
        let marker = fixture.ws.join("marker.txt");
        let mut request = fixture.request(&leaves_a_grandchild(&marker));
        request.timeout_ms = Some(2500);
        let started = Instant::now();
        let result = fixture
            .runner
            .run(request, mode, CancellationToken::new(), None)
            .await
            .unwrap();
        assert!(result.timed_out && !result.aborted, "{result:?}");
        assert_eq!(result.exit_code, None);
        assert!(result.output.contains("ready"), "{:?}", result.output);
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{:?}",
            started.elapsed()
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(
            !marker.exists(),
            "{mode:?}: the grandchild survived the timeout"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cancellation_kills_the_whole_process_tree() {
    for mode in [WorkspaceWrite, FullAccess] {
        let fixture = Fixture::new();
        let marker = fixture.ws.join("marker.txt");
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let on_output = Box::new(move |text: &str| {
            if text.contains("ready") {
                trigger.cancel();
            }
        });
        let started = Instant::now();
        let result = fixture
            .runner
            .run(
                fixture.request(&leaves_a_grandchild(&marker)),
                mode,
                cancel,
                Some(on_output),
            )
            .await
            .unwrap();
        assert!(result.aborted && !result.timed_out, "{result:?}");
        assert_eq!(result.exit_code, None);
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(
            !marker.exists(),
            "{mode:?}: the grandchild survived cancellation"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_call_kills_the_process_tree() {
    let fixture = Fixture::new();
    let marker = fixture.ws.join("marker.txt");
    let ready = Arc::new(tokio::sync::Notify::new());
    let notify = ready.clone();
    let on_output = Box::new(move |text: &str| {
        if text.contains("ready") {
            notify.notify_one();
        }
    });
    let command = leaves_a_grandchild(&marker);
    let run = fixture.runner.run(
        fixture.request(&command),
        FullAccess,
        CancellationToken::new(),
        Some(on_output),
    );
    tokio::select! {
        result = run => panic!("finished early: {result:?}"),
        () = ready.notified() => {}
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!marker.exists(), "the grandchild survived the dropped call");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_already_cancelled_call_runs_nothing() {
    let fixture = Fixture::new();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = fixture
        .runner
        .run(
            fixture.request("Set-Content ran.txt x"),
            FullAccess,
            cancel,
            None,
        )
        .await
        .unwrap();
    assert!(result.aborted);
    assert!(!fixture.ws.join("ran.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn output_is_streamed_and_only_the_tail_is_returned() {
    let fixture = Fixture::with(|options| options.max_output_bytes = 1000);
    let seen: Arc<Mutex<(String, Option<Instant>)>> = Arc::default();
    let sink = seen.clone();
    let on_output = Box::new(move |text: &str| {
        let mut seen = sink.lock().unwrap();
        seen.1.get_or_insert_with(Instant::now);
        seen.0.push_str(text);
    });
    let command = "Write-Output first; Start-Sleep -Seconds 3; 1..3000 | ForEach-Object { \"line $_ あいうえお\" }";
    let result = fixture
        .runner
        .run(
            fixture.request(command),
            ReadOnly,
            CancellationToken::new(),
            Some(on_output),
        )
        .await
        .unwrap();
    let finished = Instant::now();
    let (streamed, first_chunk) = seen.lock().unwrap().clone();
    assert!(
        finished - first_chunk.unwrap() > Duration::from_secs(2),
        "output arrived only at the end"
    );
    assert!(result.truncated);
    assert!(result.output.len() <= 1000);
    assert!(
        result.output.trim_end().ends_with("line 3000 あいうえお"),
        "{:?}",
        result.output
    );
    assert!(streamed.starts_with("first"));
    assert!(streamed.contains("line 1 あいうえお"));
    assert!(streamed.ends_with(&result.output));
    assert!(!streamed.contains('\u{FFFD}'));
}

#[tokio::test(flavor = "multi_thread")]
async fn endless_output_does_not_starve_the_timeout() {
    let fixture = Fixture::new();
    let mut request = fixture.request("while ($true) { 'spam spam spam spam' }");
    request.timeout_ms = Some(3000);
    let started = Instant::now();
    let result = fixture
        .runner
        .run(request, ReadOnly, CancellationToken::new(), None)
        .await
        .unwrap();
    assert!(
        result.timed_out && result.truncated,
        "timed_out={} truncated={}",
        result.timed_out,
        result.truncated
    );
    assert!(result.output.len() <= 64_000);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_process_holding_the_pipe_does_not_hang_the_call() {
    for mode in [WorkspaceWrite, FullAccess] {
        let fixture = Fixture::new();
        let marker = fixture.ws.join("background.txt");
        let script = format!(
            "Start-Sleep -Seconds 6; Set-Content -LiteralPath {} x",
            q(&marker)
        );
        let command = format!(
            "Start-Process -FilePath (Get-Process -Id $PID).Path -NoNewWindow \
             -ArgumentList '-NoProfile','-NonInteractive','-Command',\"{}\"; Write-Output done",
            script.replace('"', "`\"")
        );
        let started = Instant::now();
        let result = fixture.run(mode, &command).await;
        assert_eq!(result.exit_code, Some(0), "{}", result.output);
        assert!(!result.timed_out);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{mode:?}: {:?}",
            started.elapsed()
        );
        tokio::time::sleep(Duration::from_secs(8)).await;
        // Confined commands leave nothing running; full access leaves it alone.
        assert_eq!(marker.exists(), mode == FullAccess, "{mode:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn credentials_in_the_parent_environment_are_not_passed_on() {
    let fixture = Fixture::new();
    // A name no other test or tool reads; set before any command starts here.
    // SAFETY: no other thread of this test binary reads this variable.
    unsafe { std::env::set_var("AD_SANDBOX_TEST_API_KEY", "must-not-leak") };
    let mut request =
        fixture.request("Write-Output \"[$env:AD_SANDBOX_TEST_API_KEY][$env:EXPLICIT_TOKEN]\"");
    request.env = vec![("EXPLICIT_TOKEN".into(), "passed".into())];
    let result = fixture
        .runner
        .run(request, FullAccess, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(result.output.trim(), "[][passed]");
}

#[tokio::test(flavor = "multi_thread")]
async fn revoke_grants_removes_the_folder_permissions() {
    let fixture = Fixture::new();
    let ws = fixture.ws.to_str().unwrap().to_string();
    let before = icacls(&[&ws]);
    fixture.run(WorkspaceWrite, "Set-Content a.txt x").await;
    fixture.run(WorkspaceWrite, "Set-Content b.txt x").await;
    let granted = icacls(&[&ws]);
    assert_eq!(
        granted.matches("S-1-5-21-").count(),
        before.matches("S-1-5-21-").count() + 1,
        "{granted}"
    );
    let report = fixture.runner.revoke_grants().await.unwrap();
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(icacls(&[&ws]), before);
    assert_eq!(
        icacls(&[fixture.ws.join("a.txt").to_str().unwrap()])
            .matches("S-1-5-21-")
            .count(),
        before.matches("S-1-5-21-").count()
    );
    assert!(!fixture.base.join("state").join("tmp").exists());
    // And the next command grants again.
    let result = fixture.run(WorkspaceWrite, "Set-Content c.txt x").await;
    assert_eq!(result.exit_code, Some(0), "{}", result.output);
}

#[tokio::test(flavor = "multi_thread")]
async fn broad_writable_folders_are_refused_before_anything_runs() {
    let fixture = Fixture::new();
    let profile = PathBuf::from(std::env::var("USERPROFILE").unwrap());
    for extra in [profile, PathBuf::from(r"C:\"), fixture.base.clone()] {
        let mut request = fixture.request("Set-Content ran.txt x");
        request.writable_roots = vec![extra.clone()];
        // `fixture.base` contains the state folder.
        let error = fixture
            .runner
            .run(request, WorkspaceWrite, CancellationToken::new(), None)
            .await
            .expect_err(&extra.display().to_string());
        assert!(
            error.to_string().contains("書き込み可能にできません"),
            "{error:#}"
        );
        assert!(!fixture.ws.join("ran.txt").exists());
    }
}

/// Folders on secondary drives often grant only Modify, which broke the old
/// app's sandbox. Reproduced here with an OWNER RIGHTS entry, which removes the
/// owner's implicit rights, so both the working and the failing case exist
/// without administrator rights.
#[tokio::test(flavor = "multi_thread")]
async fn folder_permissions_modify_only_works_and_no_write_dac_fails_clearly() {
    let fixture = Fixture::new();
    let user = format!(
        "{}\\{}",
        std::env::var("USERDOMAIN").unwrap(),
        std::env::var("USERNAME").unwrap()
    );
    let modify_only = fixture.base.join("modify-only");
    let locked = fixture.base.join("no-write-dac");
    for dir in [&modify_only, &locked] {
        std::fs::create_dir_all(dir).unwrap();
        // Replace inherited entries with Modify for the user, as on those drives.
        icacls(&[
            dir.to_str().unwrap(),
            "/inheritance:r",
            "/grant:r",
            &format!("{user}:(OI)(CI)M"),
        ]);
    }
    // The owner keeps its implicit WRITE_DAC in the first folder only.
    icacls(&[locked.to_str().unwrap(), "/grant", "*S-1-3-4:(OI)(CI)RX"]);

    let mut request = fixture.request("Set-Content ok.txt x");
    request.cwd = modify_only.clone();
    let result = fixture
        .runner
        .run(request, WorkspaceWrite, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(result.exit_code, Some(0), "{}", result.output);
    assert!(modify_only.join("ok.txt").exists());

    let mut request = fixture.request("Set-Content ran.txt x");
    request.cwd = locked.clone();
    let error = fixture
        .runner
        .run(request, WorkspaceWrite, CancellationToken::new(), None)
        .await
        .expect_err("preparing a folder without WRITE_DAC must fail");
    assert!(error.to_string().contains("WRITE_DAC"), "{error:#}");
    assert!(!locked.join("ran.txt").exists());
    // The failed folder is not recorded as granted.
    let record = std::fs::read_to_string(fixture.base.join("state/grants.json")).unwrap();
    assert!(!record.contains("no-write-dac"), "{record}");
}

#[tokio::test(flavor = "multi_thread")]
async fn git_bash_runs_with_full_access() {
    let fixture = Fixture::with(|options| options.shell = Some(ShellKind::GitBash));
    if fixture.runner.shell(FullAccess).is_err() {
        eprintln!("skipped: Git Bash is not installed");
        return;
    }
    let result = fixture
        .run(FullAccess, "echo \"hi $((1+1))\" && pwd; exit 5")
        .await;
    assert_eq!(result.exit_code, Some(5), "{}", result.output);
    assert!(result.output.contains("hi 2"), "{}", result.output);
}

/// MSYS2 cannot start under a restricted token, so the runner says so instead
/// of letting bash fail obscurely, or switching to a shell nobody chose.
#[tokio::test(flavor = "multi_thread")]
async fn git_bash_is_refused_in_the_sandbox() {
    let fixture = Fixture::with(|options| options.shell = Some(ShellKind::GitBash));
    for mode in [ReadOnly, WorkspaceWrite] {
        let error = fixture
            .runner
            .run(
                fixture.request("echo x > ran.txt"),
                mode,
                CancellationToken::new(),
                None,
            )
            .await
            .expect_err("Git Bash must not start in the sandbox");
        assert!(error.to_string().contains("Git Bash"), "{error:#}");
        assert!(!fixture.ws.join("ran.txt").exists());
    }
}

/// Node on PATH, which the PTC engine runs on; the test that needs it is skipped without it.
fn node() -> Option<PathBuf> {
    std::env::var("PATH")
        .ok()?
        .split(';')
        .map(|dir| Path::new(dir.trim_matches('"')).join("node.exe"))
        .find(|path| path.is_file() && !path.to_string_lossy().contains("WindowsApps"))
}

/// A long-running program as the PTC engine is started: Node reads requests on its piped
/// stdin, answers on stdout and stderr, and its writes are limited like a command's.
#[tokio::test(flavor = "multi_thread")]
async fn a_spawned_program_keeps_its_pipes_and_the_mode_limits() {
    use std::io::{BufRead, BufReader, Read, Write};
    let Some(node) = node() else {
        eprintln!("skipped: no node.exe on PATH");
        return;
    };
    const SCRIPT: &str = "const fs = require('fs'); \
        require('readline').createInterface({ input: process.stdin }).on('line', (line) => { \
          const [what, file] = JSON.parse(line); \
          if (what === 'exit') process.exit(3); \
          try { fs.writeFileSync(file, 'x'); console.log('wrote') } catch (e) { console.log('denied ' + e.code) } \
          console.error('to stderr') })";
    let fixture = Fixture::new();
    for mode in [WorkspaceWrite, ReadOnly, FullAccess] {
        let inside = fixture.ws.join(format!("inside-{mode:?}.txt"));
        let outside = fixture.outside.join(format!("outside-{mode:?}.txt"));
        let request = ad_core::ProcessRequest {
            program: node.clone(),
            args: vec!["-e".into(), SCRIPT.into()],
            cwd: fixture.ws.clone(),
            ..Default::default()
        };
        let mut process = fixture.runner.spawn(request, mode).await.unwrap();
        let mut lines = BufReader::new(process.stdout);
        let mut ask = |what: &str, file: &Path| {
            let line = serde_json::json!([what, file]).to_string() + "\n";
            process.stdin.write_all(line.as_bytes()).unwrap();
            process.stdin.flush().unwrap();
            let mut answer = String::new();
            lines.read_line(&mut answer).unwrap();
            answer.trim().to_string()
        };
        let wrote_inside = ask("write", &inside);
        let wrote_outside = ask("write", &outside);
        println!("[{mode:?}] inside: {wrote_inside}, outside: {wrote_outside}");
        assert_eq!(
            wrote_inside == "wrote",
            mode != ReadOnly,
            "{mode:?}: {wrote_inside}"
        );
        assert_eq!(
            wrote_outside == "wrote",
            mode == FullAccess,
            "{mode:?}: {wrote_outside}"
        );
        assert_eq!(inside.exists(), mode != ReadOnly);
        assert_eq!(outside.exists(), mode == FullAccess);
        process.stdin.write_all(b"[\"exit\"]\n").unwrap();
        process.stdin.flush().unwrap();
        let control = process.control.clone();
        let code = tokio::task::spawn_blocking(move || control.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(code, 3);
        let mut errors = String::new();
        process.stderr.read_to_string(&mut errors).unwrap();
        assert!(errors.contains("to stderr"), "{errors}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn killing_a_spawned_program_ends_its_tree() {
    let fixture = Fixture::new();
    let marker = fixture.ws.join("late.txt");
    for mode in [FullAccess, WorkspaceWrite] {
        let shell = fixture.runner.shell(mode).unwrap();
        let request = ad_core::ProcessRequest {
            program: shell.path,
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                leaves_a_grandchild(&marker),
            ],
            cwd: fixture.ws.clone(),
            ..Default::default()
        };
        let process = fixture.runner.spawn(request, mode).await.unwrap();
        let control = process.control.clone();
        let waiting = tokio::task::spawn_blocking(move || control.wait());
        // Time for the grandchild to start.
        tokio::time::sleep(Duration::from_millis(2000)).await;
        let started = Instant::now();
        process.control.kill();
        waiting.await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!marker.exists(), "{mode:?}: a grandchild outlived the kill");
    }
}
