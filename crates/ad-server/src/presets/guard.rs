//! Which tasks may work while a preset runs (the old `guard` and `room`). A run that writes
//! takes its folder: other work there waits for it. Ordinary tasks the user opens beside it
//! and tasks that only read may go on; an opinion review, which only reads, blocks nobody
//! but its own parent while that parent writes the brief.

use std::path::{Path, PathBuf};

use ad_codex::store::Meta;
use anyhow::bail;

use super::model::{Phase, Run, Source, WorkerKind};
use super::{ACTING, Presets};
use crate::tasks::model::Thread;

const USE_THE_RESULT: &str = "委託の担当には結果画面から操作してください";
const TEAM_AT_WORK: &str = "同じフォルダーのチーム作業が終わっていません";

/// The folder's real path, so that two spellings of one folder compare equal. What does
/// not exist yet keeps its spelling below the deepest part that does.
fn workspace_key(folder: &str) -> PathBuf {
    let resolved = std::path::absolute(folder).unwrap_or_else(|_| PathBuf::from(folder));
    let mut ancestor = resolved.as_path();
    let mut real = loop {
        if let Ok(found) = std::fs::canonicalize(ancestor) {
            let rest = resolved.strip_prefix(ancestor).unwrap_or(Path::new(""));
            break found.join(rest);
        }
        match ancestor.parent() {
            Some(parent) => ancestor = parent,
            None => break resolved.clone(),
        }
    };
    if cfg!(windows) {
        real = PathBuf::from(real.to_string_lossy().to_lowercase());
    }
    real
}

/// Whether one folder is the other or inside it.
pub(crate) fn workspaces_overlap(a: &str, b: &str) -> bool {
    let (a, b) = (workspace_key(a), workspace_key(b));
    a.starts_with(&b) || b.starts_with(&a)
}

/// Whether two spellings name the same folder: `\\?\`, `/` and, on Windows, the case
/// do not tell them apart.
pub(crate) fn same_folder(a: &str, b: &str) -> bool {
    workspace_key(a) == workspace_key(b)
}

/// A task, or only a folder, about to be used.
pub(super) struct Target<'a> {
    pub id: Option<&'a str>,
    pub workspace: &'a str,
    /// The run whose worker the task is.
    pub preset: Option<&'a str>,
    /// A task of its own, which may work beside a run it has no part in.
    pub ordinary: bool,
    pub read_only: bool,
}

impl<'a> Target<'a> {
    /// A folder, or a team's member in it.
    fn folder(workspace: &'a str, id: Option<&'a str>) -> Target<'a> {
        Target {
            id,
            workspace,
            preset: None,
            ordinary: false,
            read_only: false,
        }
    }
}

/// What is asking.
#[derive(Default)]
pub(super) struct Context<'a> {
    /// The run that does this itself.
    pub run: Option<&'a str>,
    /// It will only read.
    pub reads_only: bool,
    /// The parent a new or continued run belongs to.
    pub source: Option<&'a Source>,
}

pub(super) fn check(runs: &[Run], target: &Target, context: &Context) -> anyhow::Result<()> {
    let worker_run = target
        .preset
        .and_then(|id| runs.iter().find(|run| run.id == id));
    for run in runs.iter().filter(|run| run.phase.active()) {
        if !workspaces_overlap(target.workspace, &run.workspace) {
            continue;
        }
        let is_parent = target.id == Some(run.source.id.as_str());
        let own_worker = target.preset == Some(run.id.as_str())
            && run
                .worker
                .as_ref()
                .is_some_and(|worker| target.id == Some(worker.id.as_str()));
        let own_parent = run.phase == Phase::Preparing && is_parent;
        if context.run == Some(run.id.as_str())
            && (own_worker && run.phase == Phase::Running || own_parent)
        {
            continue;
        }
        // A review that only reads leaves its parent free once the brief is written.
        if run.reads_only() && matches!(run.phase, Phase::Running | Phase::Verifying) && is_parent {
            continue;
        }
        // Independent ordinary tasks may work beside a run.
        if !is_parent && !own_worker && (target.ordinary || target.read_only) {
            continue;
        }
        // Its own parent and worker stay guarded.
        let reading =
            context.reads_only || run.reads_only() || worker_run.is_some_and(Run::reads_only);
        let same_source = is_parent || context.source == Some(&run.source);
        if reading && !same_source && !own_worker {
            continue;
        }
        bail!(
            "{}が実行中です（{} / {} / {}）",
            run.kind.label(),
            run.title,
            run.id,
            run.workspace
        );
    }
    if target.preset.is_some() && context.run != target.preset {
        bail!(USE_THE_RESULT);
    }
    Ok(())
}

impl Presets {
    /// The runs a check looks at, taken out of the lock: comparing folders reads the disk.
    fn guarding(&self, preset: Option<&str>) -> Vec<Run> {
        self.lock()
            .runs
            .iter()
            .filter(|run| run.phase.active() || preset == Some(run.id.as_str()))
            .cloned()
            .collect()
    }

    fn check_target(&self, target: &Target, context: &Context) -> anyhow::Result<()> {
        check(&self.guarding(target.preset), target, context)
    }

    pub(super) fn guard_thread(&self, thread: &Thread) -> anyhow::Result<()> {
        if thread.side_chat_of.is_some() {
            return Ok(());
        }
        let mark = |name: &str| thread.extra.get(name).filter(|mark| !mark.is_null());
        let preset = mark("preset").and_then(|mark| mark["runId"].as_str());
        let acting = ACTING.try_with(Clone::clone).ok();
        let target = Target {
            id: Some(&thread.id),
            workspace: &thread.workspace,
            preset,
            ordinary: mark("team").is_none() && mark("preset").is_none(),
            read_only: thread.permission_mode == ad_core::PermissionMode::ReadOnly,
        };
        let context = Context {
            run: acting.as_deref(),
            ..Context::default()
        };
        self.check_target(&target, &context)
    }

    /// A message to a Codex task. `member`: a team's task, which is not on its own.
    pub fn guard_codex(&self, meta: &Meta, member: bool) -> anyhow::Result<()> {
        if meta.is_side_chat() || meta.is_subagent() {
            return Ok(());
        }
        let target = Target {
            id: Some(&meta.id),
            workspace: &meta.workspace,
            preset: None,
            ordinary: !member,
            read_only: meta.permission_mode == "read-only",
        };
        self.check_target(&target, &Context::default())
    }

    /// A message to an AGY task. A team's leader is not on its own, as a team's Codex task is
    /// not. AGY has no read-only mode, so nothing about it reads only.
    pub fn guard_agy(&self, meta: &ad_claude::agy_tasks::Meta) -> anyhow::Result<()> {
        let member = meta.team.is_some() || self.app()?.teams.agy_team(&meta.id).is_some();
        let target = Target {
            id: Some(&meta.id),
            workspace: &meta.workspace,
            preset: None,
            ordinary: !member,
            read_only: false,
        };
        self.check_target(&target, &Context::default())
    }

    /// Something typed or sent into a Claude Code task.
    pub fn guard_terminal(&self, id: &str, workspace: &str, member: bool) -> anyhow::Result<()> {
        let target = Target {
            id: Some(id),
            workspace,
            preset: None,
            ordinary: !member,
            read_only: false,
        };
        self.check_target(&target, &Context::default())
    }

    /// Work of a team's member that does not run as an ordinary task.
    pub fn guard_member(&self, workspace: &str, task: Option<&str>) -> anyhow::Result<()> {
        self.check_target(&Target::folder(workspace, task), &Context::default())
    }

    /// Whether a new or continued run may take its folder.
    pub(super) fn room(
        &self,
        workspace: &str,
        reads_only: bool,
        source: &Source,
    ) -> anyhow::Result<()> {
        // Only writers wait for other writers.
        if !reads_only && self.app()?.teams.writing_in(workspace) {
            bail!(TEAM_AT_WORK);
        }
        let context = Context {
            run: None,
            reads_only,
            source: Some(source),
        };
        self.check_target(&Target::folder(workspace, None), &context)
    }

    /// Whether `task` is a worker of some run, which the lists do not show.
    pub fn is_worker(&self, kind: WorkerKind, task: &str) -> bool {
        self.lock().runs.iter().any(|run| {
            run.worker
                .as_ref()
                .is_some_and(|worker| worker.kind == kind && worker.id == task)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets::model::{Kind, Worker, tests::run};

    fn at(folder: &Path, phase: Phase, review_mode: Option<&str>) -> Run {
        let kind = match review_mode {
            Some(_) => Kind::Review,
            None => Kind::Delegate,
        };
        let mut run = run(kind, review_mode);
        run.workspace = folder.to_string_lossy().into_owned();
        run.phase = phase;
        run.worker = Some(Worker {
            kind: WorkerKind::Thread,
            id: "worker".into(),
        });
        run
    }

    fn target<'a>(id: &'a str, workspace: &'a str, preset: Option<&'a str>) -> Target<'a> {
        Target {
            id: Some(id),
            workspace,
            preset,
            ordinary: preset.is_none(),
            read_only: false,
        }
    }

    #[test]
    fn a_writing_run_holds_its_parent_and_worker_but_not_other_tasks() {
        let folder = std::env::temp_dir().join(format!("ad-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(folder.join("inner")).unwrap();
        let runs = vec![at(&folder, Phase::Running, None)];
        let here = folder.to_string_lossy().into_owned();
        let inner = folder.join("inner").to_string_lossy().into_owned();
        let none = Context::default();
        let own = Context {
            run: Some(&runs[0].id),
            ..Context::default()
        };
        // The parent waits; another ordinary task does not.
        assert!(check(&runs, &target("parent", &here, None), &none).is_err());
        assert!(check(&runs, &target("other", &inner, None), &none).is_ok());
        // A team's member there waits too, wherever below the folder it works.
        let member = Target::folder(&inner, Some("member"));
        assert!(check(&runs, &member, &none).is_err());
        assert!(check(&runs, &Target::folder(&inner, None), &none).is_err());
        // The worker takes only what the run itself sends.
        let worker = target("worker", &here, Some(&runs[0].id));
        assert!(check(&runs, &worker, &own).is_ok());
        assert!(check(&runs, &worker, &none).is_err());
        // Even once the run is over.
        let done = vec![at(&folder, Phase::Completed, None)];
        let error = check(&done, &worker, &none).unwrap_err().to_string();
        assert_eq!(error, USE_THE_RESULT);
        assert!(check(&done, &target("parent", &here, None), &none).is_ok());
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// The spellings of one folder that the app compares: the verbatim prefix a shell gives,
    /// `/`, and on Windows the case.
    #[cfg(windows)]
    #[test]
    fn one_folder_is_recognised_in_its_other_spellings() {
        let folder = std::env::temp_dir().join(format!("ad-guard-same-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(folder.join("child")).unwrap();
        let plain = folder.to_string_lossy().into_owned();
        let verbatim = format!(r"\\?\{plain}");
        let slashed = plain.replace('\\', "/");
        assert!(same_folder(&plain, &verbatim), "{plain} / {verbatim}");
        assert!(same_folder(&plain, &slashed), "{plain} / {slashed}");
        assert!(same_folder(&plain, &plain.to_uppercase()), "{plain}");
        assert!(!same_folder(
            &plain,
            &folder.join("child").to_string_lossy()
        ));
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn an_opinion_review_blocks_only_its_parent_while_it_is_asked() {
        let folder = std::env::temp_dir();
        let here = folder.to_string_lossy().into_owned();
        let preparing = vec![at(&folder, Phase::Preparing, Some("opinion"))];
        let none = Context::default();
        assert!(check(&preparing, &target("parent", &here, None), &none).is_err());
        assert!(check(&preparing, &Target::folder(&here, Some("m")), &none).is_ok());
        let running = vec![at(&folder, Phase::Running, Some("opinion"))];
        assert!(check(&running, &target("parent", &here, None), &none).is_ok());
        // A writer may start beside it, unless it is from the same parent while preparing.
        let source = Source {
            kind: crate::presets::model::SourceKind::Thread,
            id: "another".into(),
        };
        let starting = Context {
            source: Some(&source),
            ..Context::default()
        };
        assert!(check(&preparing, &Target::folder(&here, None), &starting).is_ok());
        let same = Context {
            source: Some(&preparing[0].source),
            ..Context::default()
        };
        assert!(check(&preparing, &Target::folder(&here, None), &same).is_err());
    }
}
