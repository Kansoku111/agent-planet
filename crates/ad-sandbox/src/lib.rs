//! The [`CommandRunner`] for Agent Desk Pi: shell commands under an OS sandbox.
//!
//! | mode | Windows | Linux | macOS |
//! |---|---|---|---|
//! | read-only | restricted token, low integrity | bubblewrap | Seatbelt |
//! | workspace-write | restricted token, folder permissions | bubblewrap | Seatbelt |
//! | full access | no sandbox | no sandbox | no sandbox |
//!
//! A confined mode that cannot be set up is an error. It never runs the command
//! with more access than asked for. The sandbox limits writes only; reads and
//! the network are not restricted. See this crate's README.md for the limits.

mod confine;
mod env;
mod grants;
mod launch;
mod output;
mod roots;
mod run;
mod shell;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ad_core::{CancellationToken, CommandRequest, CommandResult, CommandRunner, PermissionMode};
use anyhow::{Context, Result};
use async_trait::async_trait;
use sha2::{Digest, Sha256};

pub use grants::RevokeReport;
pub use shell::{ShellInfo, ShellKind};

use env::Environment;
use grants::GrantStore;
use launch::{Confinement, LaunchSpec};

/// Settings of a [`SandboxRunner`]. The limits default to the old app's.
#[derive(Clone, Debug)]
pub struct SandboxOptions {
    /// A folder owned by the app, inside its data folder. Holds the record of
    /// folder permissions and the private temp folders. Sandboxed commands
    /// cannot be given write access to a folder that contains it.
    pub state_dir: PathBuf,
    /// None uses PowerShell on Windows and bash elsewhere.
    pub shell: Option<ShellKind>,
    /// An explicit shell executable of that kind, instead of searching.
    pub shell_path: Option<PathBuf>,
    /// Only the last this many bytes of output are returned. The output
    /// callback still receives everything.
    pub max_output_bytes: usize,
    /// Used when a request has no timeout.
    pub default_timeout: Duration,
    /// Requests asking for longer are cut to this.
    pub max_timeout: Duration,
}

impl SandboxOptions {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
            shell: None,
            shell_path: None,
            max_output_bytes: 64_000,
            default_timeout: Duration::from_secs(120),
            max_timeout: Duration::from_secs(600),
        }
    }
}

/// Runs commands under a [`PermissionMode`]. Cheap to share through an `Arc`;
/// use one per state folder.
pub struct SandboxRunner {
    options: SandboxOptions,
    grants: Arc<GrantStore>,
}

impl SandboxRunner {
    pub fn new(options: SandboxOptions) -> Self {
        let grants = Arc::new(GrantStore::new(options.state_dir.join("grants.json")));
        Self { options, grants }
    }

    /// The shell that commands in `mode` run in. Tool descriptions should use
    /// this: on Windows a confined mode can end up with Windows PowerShell 5.1
    /// where full access gets PowerShell 7, because the Microsoft Store build
    /// cannot start inside the sandbox.
    ///
    /// An error means commands in `mode` cannot run; another shell is never
    /// substituted for a chosen one, since commands are written for a shell.
    pub fn shell(&self, mode: PermissionMode) -> Result<ShellInfo> {
        let kind = self.options.shell.unwrap_or_else(ShellInfo::platform_default);
        let restricted = cfg!(windows) && mode != PermissionMode::FullAccess;
        // MSYS2 needs shared memory and kernel object folders that a restricted
        // token cannot create; bash dies during start-up with Win32 error 5.
        anyhow::ensure!(
            !(restricted && kind == ShellKind::GitBash),
            "Git Bash は Windows のサンドボックス内では起動できません。コマンドは実行していません。\
             読み取り専用か作業フォルダ限定で使うときはシェルを PowerShell にするか、全権限を選んでください"
        );
        shell::resolve(
            kind,
            restricted,
            self.options.shell_path.as_deref(),
            &|name| std::env::var(name).ok(),
            // Not following links: Store aliases cannot be opened, only started.
            &|path| std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_dir()),
        )
    }

    /// Removes the folder permissions that workspace-write commands added
    /// (Windows only; a no-op elsewhere) and deletes the private temp folders.
    /// Call it while no command is running.
    pub async fn revoke_grants(&self) -> Result<RevokeReport> {
        let grants = self.grants.clone();
        let temps: Vec<PathBuf> = std::iter::once(self.options.state_dir.join("tmp"))
            .chain(scratch_path(&self.options.state_dir))
            .collect();
        tokio::task::spawn_blocking(move || {
            let report = platform::revoke_all(&grants)?;
            for temp in temps {
                match std::fs::remove_dir_all(&temp) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(error).with_context(|| format!("delete {}", temp.display()));
                    }
                    _ => {}
                }
            }
            Ok(report)
        })
        .await
        .context("revoke the sandbox permissions")?
    }

    fn preparation(&self, request: &CommandRequest, mode: PermissionMode) -> Result<Preparation> {
        anyhow::ensure!(!request.command.contains('\0'), "コマンドに NUL 文字が含まれています");
        Ok(Preparation {
            shell: self.shell(mode)?,
            state_dir: self.options.state_dir.clone(),
            request: request.clone(),
            mode,
        })
    }
}

/// The owned inputs of the blocking part of starting a command.
struct Preparation {
    shell: ShellInfo,
    state_dir: PathBuf,
    request: CommandRequest,
    mode: PermissionMode,
}

impl Preparation {
    fn build(self) -> Result<LaunchSpec> {
        let Self { shell, state_dir, request, mode } = self;
        let canonical = roots::canonical_dir(&request.cwd)?;
        let cwd = if request.cwd.is_absolute() { request.cwd.clone() } else { canonical };
        let mut env = Environment::for_command(std::env::vars_os(), &request.env);
        let confinement = match mode {
            PermissionMode::FullAccess => None,
            PermissionMode::ReadOnly => {
                let scratch = low_integrity_scratch(&state_dir);
                if let Some(scratch) = &scratch {
                    set_temp(&mut env, &request, scratch);
                }
                Some(Confinement::ReadOnly { scratch })
            }
            PermissionMode::WorkspaceWrite => {
                std::fs::create_dir_all(&state_dir)
                    .with_context(|| format!("create {}", state_dir.display()))?;
                let mut protected = roots::Protected::from_environment();
                // Writing the app's own state would let a command change what
                // later commands are allowed to do.
                protected.keep_outside(&roots::canonical_dir(&state_dir)?);
                let roots = roots::writable_roots(&request.cwd, &request.writable_roots, &protected)?;
                let temp_dir = private_temp(&state_dir, &roots[0])?;
                set_temp(&mut env, &request, &temp_dir);
                Some(Confinement::Writable { roots, temp_dir })
            }
        };
        Ok(LaunchSpec { argv: shell.argv(&request.command), cwd, env, confinement })
    }
}

/// Points the command's temp variables at `dir`, unless the request set them.
fn set_temp(env: &mut Environment, request: &CommandRequest, dir: &Path) {
    for name in ["TEMP", "TMP", "TMPDIR"] {
        if !request.env.iter().any(|(set, _)| set.eq_ignore_ascii_case(name)) {
            env.set(name, dir.as_os_str());
        }
    }
}

/// A short folder name that stands for `path`.
fn folder_name(path: &Path) -> String {
    let digest = Sha256::digest(roots::comparison_key(path).as_os_str().as_encoded_bytes());
    digest[..8].iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The system temp folder holds other programs' files, so each working
/// directory gets its own instead (as the old app did).
fn private_temp(state_dir: &Path, workspace: &Path) -> Result<PathBuf> {
    let path = state_dir.join("tmp").join(folder_name(workspace));
    std::fs::create_dir_all(&path).with_context(|| format!("create {}", path.display()))?;
    roots::canonical_dir(&path)
}

/// Where the read-only temp folder of this state folder lives (Windows). A
/// low-integrity process can write only to objects labeled low. Folders under
/// LocalLow inherit that label; labeling one elsewhere would need WRITE_OWNER.
fn scratch_path(state_dir: &Path) -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let local_low = PathBuf::from(std::env::var_os("USERPROFILE")?).join("AppData").join("LocalLow");
    local_low.is_dir().then(|| local_low.join("AgentDeskPi-sandbox").join(folder_name(state_dir)))
}

/// None leaves PowerShell restricted but does not weaken the sandbox.
fn low_integrity_scratch(state_dir: &Path) -> Option<PathBuf> {
    let path = scratch_path(state_dir)?;
    std::fs::create_dir_all(&path).ok()?;
    roots::canonical_dir(&path).ok()
}

fn aborted() -> CommandResult {
    CommandResult { aborted: true, ..CommandResult::default() }
}

/// Restores the "any lifetime" in the output callback's type.
///
/// `#[async_trait]` names every elided lifetime in a trait method, including the
/// one inside `Box<dyn Fn(&str)>` in `CommandRunner::run`, so the type an
/// implementation receives only accepts strings that outlive the whole call.
/// ad-core should declare the callback through a type alias, which the macro
/// leaves alone; this function then does nothing and can be removed.
macro_rules! any_lifetime {
    ($callback:expr) => {
        // SAFETY: only the argument's lifetime differs, so the layout is the
        // same. Callers build this from closures over `&str` of any lifetime,
        // which copy what they keep; the strings passed live only for the call.
        unsafe {
            #[allow(clippy::useless_transmute, clippy::missing_transmute_annotations)]
            std::mem::transmute::<_, Option<run::OnOutput>>($callback)
        }
    };
}

#[async_trait]
impl CommandRunner for SandboxRunner {
    async fn run(
        &self,
        request: CommandRequest,
        mode: PermissionMode,
        cancel: CancellationToken,
        on_output: Option<Box<dyn Fn(&str) + Send + Sync>>,
    ) -> Result<CommandResult> {
        if cancel.is_cancelled() {
            return Ok(aborted());
        }
        let timeout = request
            .timeout_ms
            .filter(|ms| *ms > 0)
            .map_or(self.options.default_timeout, Duration::from_millis)
            .min(self.options.max_timeout);
        let preparation = self.preparation(&request, mode)?;
        let grants = self.grants.clone();
        // Also fires when the caller drops this future, so that a command nobody
        // waits for is not started.
        let launch = cancel.child_token();
        let _abandoned = launch.clone().drop_guard();
        // Preparing a large folder can take a while, so it must not block the
        // runtime. A process started just as the caller goes away is killed
        // when the unused result is dropped.
        let start = tokio::task::spawn_blocking(move || -> Result<_> {
            let spec = preparation.build()?;
            platform::spawn(&spec, &grants, &launch)
        });
        let started = tokio::select! {
            started = start => started.context("start the command")??,
            () = cancel.cancelled() => None,
        };
        let Some((process, output)) = started else {
            return Ok(aborted());
        };
        let limits = run::Limits {
            timeout,
            max_output_bytes: self.options.max_output_bytes,
            kill_leftovers: mode != PermissionMode::FullAccess,
        };
        run::follow(process, output, limits, cancel, any_lifetime!(on_output)).await
    }
}
