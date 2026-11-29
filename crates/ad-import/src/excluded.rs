//! Old data this app does not take, listed with the reason so that nothing goes missing
//! silently.
//!
//! GP, CL and team tasks are left out rather than copied as read-only history: this app
//! cannot tell a read-only task from one that can go on, so a GP or team conversation copied
//! as an ordinary task could be continued by another engine and billed another way.
//!
//! This app's GP tasks use the old files, but continuing one also needs Codex's own record of
//! the conversation (under the old `codex-home/`, next to its sign-in) and a way to add a
//! task to the running GP list; CL and team tasks do not exist here yet. Nothing here stops
//! a later import from bringing them: the old data is untouched.

use serde::Serialize;
use serde_json::Value;

use crate::source::{OldHome, read_json};
use crate::tasks::{Kind, safe_id, title_of};

/// Titles listed per group; the count says how many there were.
const LISTED: usize = 100;

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Excluded {
    pub label: String,
    pub reason: String,
    pub count: usize,
    pub titles: Vec<String>,
}

#[derive(Default)]
struct Group {
    count: usize,
    titles: Vec<String>,
}

impl Group {
    fn add(&mut self, title: String) {
        self.count += 1;
        if self.titles.len() < LISTED {
            self.titles.push(title);
        }
    }

    fn into(self, label: &str, reason: &str, list: &mut Vec<Excluded>) {
        if self.count > 0 {
            list.push(Excluded {
                label: label.into(),
                reason: reason.into(),
                count: self.count,
                titles: self.titles,
            });
        }
    }
}

/// Lists of the old app that cannot be read, for the user.
fn read_list(old: &OldHome, name: &str, problems: &mut Vec<String>) -> Value {
    match read_json(&old.join(name)) {
        Ok(value) => value.unwrap_or(Value::Null),
        Err(error) => {
            problems.push(format!(
                "旧版の {name} を{error}。この分は一覧にできません。"
            ));
            Value::Null
        }
    }
}

fn set(value: &Value) -> bool {
    !matches!(value, Value::Null | Value::Bool(false))
}

/// `tasks` are the ordinary tasks' list entries that are not imported.
pub(crate) fn excluded(
    old: &OldHome,
    tasks: &[(Kind, &Value)],
    problems: &mut Vec<String>,
) -> Vec<Excluded> {
    let [
        mut gp,
        mut cl,
        mut teams,
        mut presets,
        mut inside,
        mut invalid,
        mut ab,
        mut side,
    ]: [Group; 8] = Default::default();
    let mut preset_workers = Group::default();
    for (kind, task) in tasks {
        let title = title_of(task);
        match kind {
            Kind::Team => teams.add(format!("{title}（通常タスク）")),
            Kind::Preset => preset_workers.add(title),
            Kind::InsideOldData => inside.add(title),
            Kind::Invalid => invalid.add(title),
            Kind::Ab => ab.count += 1,
            Kind::SideChat => side.count += 1,
            Kind::Ordinary => {}
        }
    }

    let ids = read_list(old, "codex-tasks.json", problems);
    for id in ids
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if !safe_id(id) {
            continue;
        }
        let record = match read_json(&old.join("codex-tasks").join(format!("{id}.json"))) {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(_) => {
                gp.add("（読めないタスク）".into());
                continue;
            }
        };
        // Internal workers the old app did not list.
        if set(&record["subagent"]) || set(&record["sideChat"]) || set(&record["ab"]) {
            continue;
        }
        if set(&record["team"]) {
            teams.add(format!("{}（GP）", title_of(&record)));
        } else {
            gp.add(title_of(&record));
        }
    }
    let terminals = read_list(old, "terminals.json", problems);
    for record in terminals["terminals"].as_array().into_iter().flatten() {
        if set(&record["team"]) {
            teams.add(format!("{}（CL）", title_of(record)));
        } else {
            cl.add(title_of(record));
        }
    }
    let saved_teams = read_list(old, "teams.json", problems);
    let team_count = saved_teams["teams"].as_array().map_or(0, |list| {
        list.iter().filter(|team| !set(&team["execution"])).count()
    });
    if teams.count == 0 && team_count > 0 {
        teams.count = team_count;
    }

    let runs = read_list(old, "task-presets/state.json", problems);
    for run in runs["runs"].as_array().into_iter().flatten() {
        presets.add(title_of(run));
    }
    if presets.count == 0 {
        presets = preset_workers;
    }
    let chats = read_list(old, "side-chats.json", problems);
    let chat_count = chats["chats"].as_object().map_or(0, serde_json::Map::len);
    side.count = side.count.max(chat_count);

    let mut list = Vec::new();
    gp.into(
        "GP（Codex）のタスク",
        "GP タスクの取り込みはまだ対応していません。通常タスクとして写すと、続きを別の仕組みと課金経路で送れてしまうため写しません。旧版のデータはそのまま残るので、旧版で引き続き見られます。",
        &mut list,
    );
    cl.into(
        "CL（Claude Code）のタスク",
        "新版の CL タスクは作成中です。会話の本体は旧版のデータではなく Claude Code 自身の記録にあり、Claude Code からはそのまま再開できます。",
        &mut list,
    );
    let team_reason = if team_count > 0 {
        format!(
            "新版のエージェントチームはまだありません（旧版のチーム {team_count} 件）。旧版のデータはそのまま残ります。"
        )
    } else {
        "新版のエージェントチームはまだありません。旧版のデータはそのまま残ります。".to_owned()
    };
    teams.into("エージェントチーム（TM）のタスク", &team_reason, &mut list);
    presets.into(
        "委託・独立レビュー",
        "新版に委託・独立レビューがまだないため写しません。",
        &mut list,
    );
    side.into(
        "サイドチャット",
        "新版のサイドチャットは作成中のため写しません。",
        &mut list,
    );
    inside.into(
        "作業フォルダが旧版のデータの中にあるタスク",
        "続けると旧版のデータに書き込むため写しません。",
        &mut list,
    );
    invalid.into(
        "記録が壊れているタスク",
        "ID か作業フォルダがありません。",
        &mut list,
    );
    ab.into(
        "AB（2 モデル相談）の作業用タスク",
        "削除された機能の内部タスクです（旧版の一覧にも出ません）。",
        &mut list,
    );
    for (name, label, reason) in [
        (
            "usage-history.json",
            "過去の使用量の記録",
            "使用量の画面は別に作成中です。旧版の記録はそのまま残ります。",
        ),
        (
            "skill-translations.json",
            "スキル説明の日本語訳",
            "新版にまだ翻訳の機能がありません。",
        ),
        (
            "codex-home",
            "Codex のサインインと会話の記録",
            "認証情報を含むため写しません。",
        ),
        (
            "chrome-tool-profile",
            "ブラウザ操作用の Chrome プロファイル",
            "サイトのログイン状態を含むため写しません。必要なサイトはログインし直してください。",
        ),
    ] {
        if old.join(name).exists() {
            list.push(Excluded {
                label: label.into(),
                reason: reason.into(),
                count: 1,
                titles: Vec::new(),
            });
        }
    }
    list
}
