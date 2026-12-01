//! The runtimes behind the side chats of GP and CL tasks (tasks/side_chat keeps which stands
//! beside which task), which start from a copy of the task's conversation: Codex's own copy
//! for GP (`thread/fork`), and for CL `claude -p` continuing a copy of the task's Claude Code
//! session, with tools that only read (the old side-chat.js).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use ad_claude::auth::{AUTH_REQUIRED, Auth};
use ad_claude::headless::{
    Extras, NewSession, Runner, RunnerEvent, RunnerOptions, Waits, side_chat_args,
};
use ad_claude::manager::check_choice;
use ad_codex::Patch;
use anyhow::{Context as _, bail};
use futures::future::BoxFuture;
use serde_json::{Value, json};

use crate::app::App;
use crate::backend::Backend;
use crate::claude::ClaudeOptions;
use crate::gp;
use crate::ops::usage::Usage;
use crate::tasks::{CODEX, SideChoice, SideCopy, SideEngines, SideSeen, SideTarget, TERMINAL};

/// The records of CL side chats, apart from every other run without a terminal (the old
/// app's folder).
const DIR: &str = "side-chat-agents";
/// `claude -p` uses an API key of the environment without asking, which the terminal asks
/// about first: like every run without a terminal it needs the user's consent. The usual
/// message points at a screen the side chat does not have.
pub const CONSENT_REQUIRED: &str = "サイドチャットは画面なしの Claude Code で動くため、課金方式の確認が必要です。下の「Claude Code の課金方式」で確認してください。";
const GONE: &str = "サイドチャットは通常のタスクでだけ使えます";
const UNKNOWN: &str = "サイドチャットの対象が不正です";

pub struct Options {
    pub home: PathBuf,
    pub backend: Arc<Backend>,
    pub claude: ClaudeOptions,
    pub claude_auth: Arc<Auth>,
    /// Hears of the subscription's limits Claude Code reports.
    pub usage: Arc<Usage>,
    /// The App, which is built after this.
    pub app: gp::AppSlot,
}

pub struct SideCopies {
    app: gp::AppSlot,
    claude_auth: Arc<Auth>,
    claude: Runner,
}

fn ids<'a>(turns: impl IntoIterator<Item = &'a Value>) -> Vec<String> {
    turns
        .into_iter()
        .filter_map(|turn| turn["id"].as_str().map(str::to_string))
        .collect()
}

fn finished(turns: &[Value]) -> Vec<String> {
    ids(turns.iter().filter(|turn| turn["status"] != "running"))
}

impl SideCopies {
    /// Must be called inside a Tokio runtime.
    pub fn start(options: Options) -> anyhow::Result<Arc<SideCopies>> {
        let (claude, mut events) = Runner::load(RunnerOptions {
            dir: options.home.join(DIR),
            environment: options.claude.environment,
            find_claude: options.claude.find_claude,
            find_agy: options.claude.find_agy,
            pricer: crate::claude::prices(options.backend),
            preflight: Some(options.claude_auth.preflight()),
            waits: Waits::default(),
        })
        .context("サイドチャットの記録を開けません")?;
        let (slot, usage) = (options.app.clone(), options.usage);
        // Ends with the runner, which holds the sending side.
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if let RunnerEvent::RateLimits(limits) = &event {
                    usage.claude_limits_reading(limits);
                }
                let Some(app) = slot.get().and_then(Weak::upgrade) else {
                    continue;
                };
                match event {
                    RunnerEvent::Session(session) => {
                        app.tasks.side_copy_changed(TERMINAL, &session.id);
                    }
                    RunnerEvent::Turn { id, turn } => {
                        app.tasks.side_copy_turn(TERMINAL, &id, &turn);
                    }
                    _ => {}
                }
            }
        });
        Ok(Arc::new(SideCopies {
            app: options.app,
            claude_auth: options.claude_auth,
            claude,
        }))
    }

    /// Whether a CL side chat is answering. A GP one counts among GP's tasks.
    pub fn busy(&self) -> bool {
        self.claude.busy()
    }

    pub async fn shutdown(&self) {
        self.claude.shutdown().await;
    }

    fn app(&self) -> anyhow::Result<Arc<App>> {
        self.app
            .get()
            .and_then(Weak::upgrade)
            .context("アプリを終了しています")
    }

    async fn check_consent(&self, workspace: &str) -> anyhow::Result<()> {
        match self.claude_auth.problem(Path::new(workspace)).await {
            Some(problem) if problem == AUTH_REQUIRED => bail!(CONSENT_REQUIRED),
            Some(problem) => bail!(problem),
            None => Ok(()),
        }
    }

    /// A read-only copy of a GP task. It ends with the last finished turn.
    async fn copy_codex(
        &self,
        id: &str,
        turns: &[Value],
        choice: Option<&SideChoice>,
    ) -> anyhow::Result<SideCopy> {
        let of = json!({ "kind": CODEX, "id": id });
        let picked = match choice {
            Some(choice) => Some((choice.named_model()?, choice.effort.as_deref())),
            None => None,
        };
        let forked = self.app()?.gp.runner.fork(id, of, picked).await?;
        let seen = match (forked.copied, forked.running) {
            // The turn it worked on is not in the copy.
            (true, true) => ids(&turns[..turns.len().saturating_sub(1)]),
            (true, false) => ids(turns),
            (false, _) => finished(turns),
        };
        let target = forked.task["id"].as_str();
        Ok(SideCopy {
            target: target.context("Codex の会話を写せませんでした")?.into(),
            copy: forked.copied,
            seen: SideSeen::Turns(seen),
        })
    }

    /// A CL task's conversation as it is now, the running turn included. A Code Mode
    /// session cannot be continued without its terminal, so it gets an excerpt.
    async fn copy_claude(
        &self,
        id: &str,
        turns: &[Value],
        choice: Option<&SideChoice>,
    ) -> anyhow::Result<SideCopy> {
        if let Some(choice) = choice {
            check_choice(choice.model.as_deref(), choice.effort.as_deref())?;
        }
        let app = self.app()?;
        let source = app.claude.side_source(id).context(GONE)?;
        let (_, file) = app.claude.conversation(id, None, 0, None).await?;
        let copy = !source.code_mode && file.is_some();
        let (model, effort) = match choice {
            Some(choice) => (choice.model.clone(), choice.effort.clone()),
            None => (source.model, source.effort),
        };
        let session = self.claude.create(NewSession {
            workspace: source.workspace,
            model,
            effort,
            args: side_chat_args(),
            fork_from: copy.then_some(source.session_id),
            ..NewSession::default()
        });
        let seen = match copy {
            true => SideSeen::Everything,
            false => SideSeen::Turns(finished(turns)),
        };
        Ok(SideCopy {
            target: session.id,
            copy,
            seen,
        })
    }
}

impl SideEngines for SideCopies {
    fn source(&self, kind: &str, id: &str) -> Option<String> {
        let app = self.app().ok()?;
        match kind {
            CODEX => {
                let meta = app.gp.runner.meta(id)?;
                let of_its_own = [&meta.team, &meta.ab, &meta.subagent, &meta.side_chat]
                    .iter()
                    .all(|part| part.is_none());
                // A team of this app leaves no mark in the record of its Codex task.
                (of_its_own && app.teams.codex_team(id).is_none()).then_some(meta.title)
            }
            TERMINAL => app.claude.side_source(id).map(|source| source.title),
            _ => None,
        }
    }

    fn conversation<'a>(
        &'a self,
        kind: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<(Vec<Value>, bool)>> {
        Box::pin(async move {
            let app = self.app()?;
            if kind == CODEX {
                return Ok((app.gp.runner.turns(id)?, app.gp.runner.running(id)));
            }
            let (snapshot, _) = app.claude.conversation(id, None, 0, None).await?;
            let turns: Vec<Value> = snapshot
                .turns
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<_, _>>()?;
            let working = app.claude.side_source(id).context(GONE)?.working
                || turns.last().is_some_and(|turn| turn["status"] == "running");
            Ok((turns, working))
        })
    }

    fn create<'a>(
        &'a self,
        kind: &'a str,
        id: &'a str,
        turns: &'a [Value],
        choice: Option<&'a SideChoice>,
    ) -> BoxFuture<'a, anyhow::Result<SideCopy>> {
        Box::pin(async move {
            match kind {
                CODEX => self.copy_codex(id, turns, choice).await,
                TERMINAL => self.copy_claude(id, turns, choice).await,
                _ => bail!(UNKNOWN),
            }
        })
    }

    fn configure<'a>(
        &'a self,
        kind: &'a str,
        target: &'a str,
        choice: &'a SideChoice,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            if kind == CODEX {
                let patch = Patch {
                    model: Some(choice.named_model()?.to_string()),
                    // Empty is the model's usual level; absent would keep the old model's.
                    effort: Some(choice.effort.clone().unwrap_or_default()),
                    ..Patch::default()
                };
                self.app()?.gp.runner.update(target, patch).await?;
                return Ok(());
            }
            check_choice(choice.model.as_deref(), choice.effort.as_deref())?;
            self.claude
                .configure(target, choice.model.clone(), choice.effort.clone())
        })
    }

    fn target(&self, kind: &str, target: &str) -> Option<SideTarget> {
        match kind {
            CODEX => {
                let app = self.app().ok()?;
                let meta = app.gp.runner.meta(target)?;
                meta.is_side_chat().then(|| SideTarget {
                    running: app.gp.runner.running(target),
                    model: meta.model,
                    effort: meta.effort,
                })
            }
            TERMINAL => self.claude.get(target).map(|session| SideTarget {
                running: session.state == "running",
                model: session.model,
                effort: session.effort,
            }),
            _ => None,
        }
    }

    fn turns(&self, kind: &str, target: &str) -> anyhow::Result<Vec<Value>> {
        if kind == CODEX {
            return self.app()?.gp.runner.turns(target);
        }
        Ok(self.claude.turns(target).unwrap_or_default())
    }

    fn ask<'a>(
        &'a self,
        kind: &'a str,
        target: &'a str,
        text: &'a str,
        context: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            if kind == CODEX {
                let runner = self.app()?.gp.runner.clone();
                return runner.run_to_start(target, text, Vec::new(), context).await;
            }
            // Checked before the turn: a refusal by the runner's own check would count as
            // asked, and what only the first question carries would be lost. A side chat made
            // for this question is dropped again.
            let session = self.claude.get(target).context(GONE)?;
            self.check_consent(&session.workspace).await?;
            let extras = Extras {
                prefix: context.to_string(),
                ..Extras::default()
            };
            self.claude.run(target, text, extras)?;
            Ok(())
        })
    }

    fn stop<'a>(&'a self, kind: &'a str, target: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            if kind == CODEX {
                self.app()?.gp.runner.stop(target).await?;
            } else {
                self.claude.stop(target);
            }
            Ok(())
        })
    }

    fn remove<'a>(&'a self, kind: &'a str, target: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            if kind == CODEX {
                return self.app()?.gp.runner.remove(target).await;
            }
            self.claude.remove(target);
            self.claude.flush().await;
            Ok(())
        })
    }

    fn kept(&self) -> Vec<(&'static str, String)> {
        let codex = self.app().into_iter().flat_map(|app| app.gp.runner.list());
        let codex = codex
            .filter(|(meta, _)| meta.is_side_chat())
            .map(|(meta, _)| (CODEX, meta.id));
        let claude = self.claude.ids().into_iter().map(|id| (TERMINAL, id));
        codex.chain(claude).collect()
    }

    fn complete(&self, kind: &str) -> bool {
        let Ok(app) = self.app() else {
            return false;
        };
        match kind {
            CODEX => app.gp.runner.damaged().is_empty(),
            TERMINAL => app.claude.recovery().is_none(),
            _ => false,
        }
    }
}
