//! Bringing the old app's data over (crates/ad-import), only when the user asks. One import
//! at a time, off the async threads; it goes on when the window that asked is gone, and any
//! window can ask how far it is.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ad_config::ApiKeyKind;
use ad_import::{ConvertedTask, Monitor, OldHome, Options, Preview, Progress, Report, Target};
use anyhow::{Context as _, anyhow, bail};
use serde_json::{Value, json};

use crate::app::App;
use crate::backend::Lists;
use crate::tasks::Tasks;
use crate::tasks::model::{Thread, Transcript};

#[derive(Default)]
struct State {
    running: bool,
    progress: Option<Progress>,
    /// The last finished import since the app started.
    report: Option<Report>,
    error: Option<String>,
}

#[derive(Default)]
pub struct ImportJob {
    state: Mutex<State>,
}

/// Marks the job as over however it ends, so that a failed one never blocks the next.
struct Running(Arc<App>);

impl Drop for Running {
    fn drop(&mut self) {
        let mut state = self.0.import.lock();
        state.running = false;
        state.progress = None;
    }
}

impl ImportJob {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn running(&self) -> bool {
        self.lock().running
    }

    /// The reply of `import.status`.
    pub fn status(&self) -> Value {
        let state = self.lock();
        json!({
            "running": state.running,
            "progress": state.progress,
            "report": state.report,
            "error": state.error,
        })
    }

    fn begin(&self) -> anyhow::Result<()> {
        let mut state = self.lock();
        if state.running {
            bail!("取り込みを実行中です。終わるまでお待ちください。");
        }
        *state = State {
            running: true,
            ..State::default()
        };
        Ok(())
    }
}

struct Sink<'a>(&'a Tasks);

impl ad_import::TaskSink for Sink<'_> {
    fn contains(&self, id: &str) -> bool {
        self.0.has_task(id)
    }

    fn has_files(&self, id: &str, session: &str) -> bool {
        self.0.has_task_files(id, session)
    }

    fn add(&self, task: &ConvertedTask) -> Result<(), String> {
        let unreadable = |error: serde_json::Error| format!("変換した記録を読めません: {error}");
        let thread: Thread = serde_json::from_value(task.thread.clone()).map_err(unreadable)?;
        let transcript: Transcript =
            serde_json::from_value(task.transcript.clone()).map_err(unreadable)?;
        self.0
            .add_imported(thread, &transcript, &task.history)
            .map_err(|error| format!("{error:#}"))
    }
}

struct Watch(Arc<App>);

impl Monitor for Watch {
    fn step(&self, progress: Progress) {
        self.0.import.lock().progress = Some(progress);
    }

    fn cancelled(&self) -> bool {
        self.0.shutdown.is_cancelled()
    }
}

/// Runs `work` with this app's side of an import. Blocks.
fn with_target<T>(app: &App, work: impl FnOnce(&Target) -> T) -> T {
    let sink = Sink(&app.tasks);
    work(&Target {
        home: &app.paths.home,
        my_pc: &app.paths.my_pc,
        attachments: &app.paths.attachments,
        settings: &app.backend.settings,
        credentials: &app.backend.credentials,
        tasks: &sink,
    })
}

fn open(source: &str, home: &Path) -> anyhow::Result<OldHome> {
    Ok(OldHome::open(source, home)?)
}

/// What an import from `source` would do. Reads only.
pub async fn preview(app: Arc<App>, source: String) -> anyhow::Result<Preview> {
    tokio::task::spawn_blocking(move || {
        let old = open(&source, &app.paths.home)?;
        Ok(with_target(&app, |target| {
            ad_import::preview(&old, target)
        })?)
    })
    .await
    .context("確認を完了できませんでした")?
}

/// Imports from `source` and tells the windows what changed.
pub async fn run(app: Arc<App>, source: String, options: Options) -> anyhow::Result<Report> {
    app.import.begin()?;
    let running = Running(app.clone());
    // A task of its own, so that it finishes even when the asking window goes away.
    let job = tokio::spawn(async move {
        let before = app.config_view();
        let work = app.clone();
        let result = tokio::task::spawn_blocking(move || {
            let old = open(&source, &work.paths.home)?;
            let watch = Watch(work.clone());
            Ok(with_target(&work, |target| {
                ad_import::run(&old, target, options, &watch)
            })?)
        })
        .await
        .unwrap_or_else(|_| {
            Err(anyhow!(
                "取り込みが途中で止まりました。もう一度実行してください。"
            ))
        });
        // Settings and keys may have changed even when a later step failed.
        app.publish_config(&before);
        {
            let mut state = app.import.lock();
            match &result {
                Ok(report) => state.report = Some(report.clone()),
                Err(error) => state.error = Some(format!("{error:#}")),
            }
        }
        drop(running);
        if let Ok(report) = &result {
            // Reads from the services: the window need not wait for it.
            let (app, copied) = (app.clone(), report.copied_keys.clone());
            tokio::spawn(async move { refresh_lists(&app, &copied).await });
        }
        result
    });
    job.await.context("取り込みを完了できませんでした")?
}

/// The model lists of the services whose keys came with the import.
async fn refresh_lists(app: &App, copied: &[ApiKeyKind]) {
    for (kind, provider) in [
        (ApiKeyKind::OpencodeGo, "opencode-go"),
        (ApiKeyKind::CommandCode, "command-code"),
    ] {
        if copied.contains(&kind) {
            let before = app.config_view();
            if app.backend.refresh_lists(Lists::Of(provider)).await {
                app.publish_config(&before);
            }
        }
    }
}
