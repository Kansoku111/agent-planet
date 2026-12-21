//! The runtimes behind the side chats of GP, CL and AG tasks. GP and CL start from a copy of
//! their conversation. AG starts its own read-only conversation with an excerpt: ACP cannot fork
//! the original. tasks/side_chat keeps which stands beside which task.
//!
//! Team side chats run on this app's own agent, so they are not copies here; this also reads
//! the team's status and member conversations for them through `App::teams`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use ad_claude::agy;
use ad_claude::auth::{AUTH_REQUIRED, Auth};
use ad_claude::headless::{
    Cli, Extras, NewSession, Runner, RunnerEvent, RunnerOptions, SessionSummary, Waits,
    side_chat_args,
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
use crate::tasks::{
    AGY, CODEX, SideChoice, SideCopy, SideEngines, SideSeen, SideTarget, TERMINAL, TeamChatMember,
    TeamChatSource, TeamChatState,
};

/// The records of CL and AG side chats, apart from every other run without a terminal.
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
    headless: Runner,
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

fn headless_kind(cli: Cli) -> &'static str {
    match cli {
        Cli::Claude => TERMINAL,
        Cli::Agy => AGY,
    }
}

impl SideCopies {
    /// Must be called inside a Tokio runtime.
    pub fn start(options: Options) -> anyhow::Result<Arc<SideCopies>> {
        let (headless, mut events) = Runner::load(RunnerOptions {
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
                        app.tasks
                            .side_copy_changed(headless_kind(session.cli), &session.id);
                    }
                    RunnerEvent::Turn { id, turn } => {
                        if let Some(session) = app.side_copies.headless.get(&id) {
                            app.tasks
                                .side_copy_turn(headless_kind(session.cli), &id, &turn);
                        }
                    }
                    _ => {}
                }
            }
        });
        Ok(Arc::new(SideCopies {
            app: options.app,
            claude_auth: options.claude_auth,
            headless,
        }))
    }

    /// Whether a headless side chat is answering. A GP one counts among GP's tasks.
    pub fn busy(&self) -> bool {
        self.headless.busy()
    }

    pub async fn shutdown(&self) {
        self.headless.shutdown().await;
    }

    fn app(&self) -> anyhow::Result<Arc<App>> {
        self.app
            .get()
            .and_then(Weak::upgrade)
            .context("アプリを終了しています")
    }

    fn headless_target(&self, kind: &str, id: &str) -> Option<SessionSummary> {
        self.headless
            .get(id)
            .filter(|session| headless_kind(session.cli) == kind)
    }

    fn check_agy_model(app: &App, model: Option<&str>) -> anyhow::Result<()> {
        if let Some(model) = model
            && let Some(reason) = app.agy.unusable(model)
        {
            bail!(reason);
        }
        Ok(())
    }

    fn new_agy(
        &self,
        id: &str,
        turns: &[Value],
        choice: Option<&SideChoice>,
    ) -> anyhow::Result<SideCopy> {
        let app = self.app()?;
        let source = app.agy_tasks.meta(id).context(GONE)?;
        let model = choice.map_or(source.model, |pick| pick.model.clone());
        Self::check_agy_model(&app, model.as_deref())?;
        let session = self.headless.create(NewSession {
            cli: Cli::Agy,
            workspace: source.workspace,
            model,
            args: agy::worker_args(false),
            instructions: format!("{}\nYou are a read-only side chat. Answer questions about the task without changing its files or conversation.", agy::HEADLESS_NOTE),
            ..NewSession::default()
        });
        Ok(SideCopy {
            target: session.id,
            copy: false,
            seen: SideSeen::Turns(finished(turns)),
        })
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
        let session = self.headless.create(NewSession {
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
    fn team_source(&self, id: &str) -> Option<TeamChatSource> {
        self.app().ok()?.teams.side_chat_source(id)
    }

    fn team_state<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<TeamChatState>>> {
        Box::pin(async move {
            let app = self.app()?;
            app.teams.side_chat_state(id).await
        })
    }

    fn team_member<'a>(
        &'a self,
        id: &'a str,
        member: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<TeamChatMember>>> {
        Box::pin(async move {
            let app = self.app()?;
            app.teams.side_chat_member(id, member).await
        })
    }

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
            AGY => {
                let meta = app.agy_tasks.meta(id)?;
                (meta.team.is_none() && app.teams.agy_team(id).is_none()).then_some(meta.title)
            }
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
            match kind {
                CODEX => return Ok((app.gp.runner.turns(id)?, app.gp.runner.running(id))),
                AGY => return Ok((app.agy_tasks.turns(id)?, app.agy_tasks.running(id))),
                TERMINAL => {}
                _ => bail!(UNKNOWN),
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
                AGY => self.new_agy(id, turns, choice),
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
            self.headless_target(kind, target).context(GONE)?;
            if kind == AGY {
                let app = self.app()?;
                Self::check_agy_model(&app, choice.model.as_deref())?;
                // The model ID itself holds the reasoning level.
                return self.headless.configure(target, choice.model.clone(), None);
            }
            check_choice(choice.model.as_deref(), choice.effort.as_deref())?;
            self.headless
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
            TERMINAL | AGY => self
                .headless_target(kind, target)
                .map(|session| SideTarget {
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
        self.headless_target(kind, target).context(GONE)?;
        Ok(self.headless.turns(target).unwrap_or_default())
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
            let session = self.headless_target(kind, target).context(GONE)?;
            if kind == AGY {
                let app = self.app()?;
                Self::check_agy_model(&app, session.model.as_deref())?;
                if let Some(reason) = app.agy.read_only_refusal().await {
                    bail!(reason);
                }
            } else {
                self.check_consent(&session.workspace).await?;
            }
            let extras = Extras {
                prefix: context.to_string(),
                ..Extras::default()
            };
            self.headless.run(target, text, extras)?;
            Ok(())
        })
    }

    fn stop<'a>(&'a self, kind: &'a str, target: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            if kind == CODEX {
                self.app()?.gp.runner.stop(target).await?;
            } else {
                self.headless_target(kind, target).context(GONE)?;
                self.headless.stop(target);
            }
            Ok(())
        })
    }

    fn remove<'a>(&'a self, kind: &'a str, target: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            if kind == CODEX {
                return self.app()?.gp.runner.remove(target).await;
            }
            self.headless_target(kind, target).context(GONE)?;
            self.headless.remove(target);
            self.headless.flush().await;
            Ok(())
        })
    }

    fn kept(&self) -> Vec<(&'static str, String)> {
        let codex = self.app().into_iter().flat_map(|app| app.gp.runner.list());
        let codex = codex
            .filter(|(meta, _)| meta.is_side_chat())
            .map(|(meta, _)| (CODEX, meta.id));
        let headless = self.headless.ids().into_iter().filter_map(|id| {
            self.headless
                .get(&id)
                .map(|session| (headless_kind(session.cli), id))
        });
        codex.chain(headless).collect()
    }

    fn complete(&self, kind: &str) -> bool {
        let Ok(app) = self.app() else {
            return false;
        };
        match kind {
            CODEX => app.gp.runner.damaged().is_empty(),
            TERMINAL => app.claude.recovery().is_none(),
            // AG task loading skips unreadable records. A missing parent here could be a
            // record the user can recover, so only an explicit deletion removes its side copy.
            AGY => false,
            _ => false,
        }
    }
}
