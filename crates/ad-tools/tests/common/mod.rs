#![allow(dead_code)] // each test binary uses a part of this

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ad_core::{
    CancellationToken, CommandRequest, CommandResult, CommandRunner, ContentBlock, PermissionMode,
    Tool, ToolContext, ToolOutput,
};
use async_trait::async_trait;
use serde_json::Value;

/// A runner that records what it was asked and answers with a prepared result.
#[derive(Default)]
pub struct FakeRunner {
    pub calls: Mutex<Vec<(CommandRequest, PermissionMode)>>,
    pub result: Mutex<Option<Result<CommandResult, String>>>,
    /// `'static` because, as `CommandRunner` is declared today, `async_trait`
    /// ties the `&str` of `on_output` to one lifetime that outlives the call.
    pub chunks: Vec<&'static str>,
}

impl FakeRunner {
    pub fn answering(result: CommandResult) -> Arc<Self> {
        Arc::new(FakeRunner {
            result: Mutex::new(Some(Ok(result))),
            ..Default::default()
        })
    }
}

#[async_trait]
impl CommandRunner for FakeRunner {
    async fn run(
        &self,
        request: CommandRequest,
        mode: PermissionMode,
        _cancel: CancellationToken,
        on_output: Option<Box<dyn Fn(&str) + Send + Sync>>,
    ) -> anyhow::Result<CommandResult> {
        self.calls.lock().unwrap().push((request, mode));
        if let Some(on_output) = on_output {
            for &chunk in &self.chunks {
                on_output(chunk);
            }
        }
        match self.result.lock().unwrap().clone() {
            Some(Ok(result)) => Ok(result),
            Some(Err(error)) => Err(anyhow::anyhow!(error)),
            None => Ok(CommandResult {
                exit_code: Some(0),
                ..Default::default()
            }),
        }
    }
}

pub struct Workspace {
    /// Holds the workspace and a sibling "outside" folder.
    pub root: tempfile::TempDir,
    pub cwd: PathBuf,
    pub outside: PathBuf,
}

impl Workspace {
    pub fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        // Canonical, so expected paths match what the tools print.
        let base = dunce::canonicalize(root.path()).unwrap();
        let cwd = base.join("work");
        let outside = base.join("outside");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::create_dir(&outside).unwrap();
        Workspace { root, cwd, outside }
    }

    pub fn file(&self, name: &str, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.cwd.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }

    pub fn text(&self, name: &str) -> String {
        std::fs::read_to_string(self.cwd.join(name)).unwrap()
    }

    pub fn ctx(&self, mode: PermissionMode) -> ToolContext {
        context(&self.cwd, mode, Arc::new(FakeRunner::default()))
    }

    pub async fn run(&self, tool: &dyn Tool, arguments: Value) -> ToolOutput {
        run(tool, arguments, &self.ctx(PermissionMode::FullAccess)).await
    }
}

pub fn context(cwd: &Path, mode: PermissionMode, runner: Arc<dyn CommandRunner>) -> ToolContext {
    ToolContext {
        cwd: cwd.to_path_buf(),
        mode,
        runner,
    }
}

pub async fn run(tool: &dyn Tool, arguments: Value, ctx: &ToolContext) -> ToolOutput {
    tool.execute("call-1", arguments, ctx, CancellationToken::new(), None)
        .await
}

pub fn text(output: &ToolOutput) -> &str {
    match &output.content[0] {
        ContentBlock::Text { text } => text,
        other => panic!("not text: {other:?}"),
    }
}

/// The output text of a call that must succeed.
pub fn ok(output: &ToolOutput) -> &str {
    assert!(!output.is_error, "{}", text(output));
    text(output)
}

/// The output text of a call that must fail.
pub fn err(output: &ToolOutput) -> &str {
    assert!(output.is_error, "{}", text(output));
    text(output)
}

/// A directory link that needs no special rights: a junction on Windows.
pub fn link_dir(link: &Path, target: &Path) {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
}
