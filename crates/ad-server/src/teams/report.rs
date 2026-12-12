//! The message a report becomes for the leader (the old teams-report.js): which child it
//! came from, what the work was, and what the leader can do next. Reports that waited
//! together go as one message, with the next steps said once.

use super::model::{Child, QueueItem, Report, Team};
use super::prompts::PREFIX;

/// What a message to the leader is marked with after [`PREFIX`].
pub fn mark_of(item: &QueueItem) -> String {
    item.id.chars().take(8).collect()
}

/// A report's text with what is known to be missing from it. Older saves lack the marks,
/// which cannot establish that the original report was complete.
fn report_text(
    text: &str,
    truncated: Option<bool>,
    preview: Option<bool>,
    from_child: bool,
    preview_only: bool,
) -> String {
    let mut notes: Vec<String> = Vec::new();
    if preview_only && preview == Some(true) {
        notes.push(
            "（保持対象外のため短縮版のみです。read_report でも省略部分は復元できません。）".into(),
        );
    } else if preview_only && preview.is_none() {
        notes.push("（保持対象外のため、キューに残る本文のみです。read_report でも追加の本文は取得できません。）".into());
    }
    if truncated == Some(true) {
        notes.push("（本文は保存上限の40,000文字で省略されています。read_report でも上限より先は取得できません。）".into());
    } else if truncated.is_none() {
        notes.push("（旧保存データのため、本文の省略状態は不明です。）".into());
    }
    // Old queued previews promised access even after the retained body was lost.
    let text = match from_child && preview.is_none() {
        true => text
            .strip_suffix("\n（続きは read_report で読めます）")
            .unwrap_or(text),
        false => text,
    };
    notes.push(text.to_string());
    notes.join("\n")
}

/// A retained report as `read_report` shows it.
pub fn kept_text(report: &Report) -> String {
    report_text(&report.text, report.truncated, None, false, false)
}

/// A queued item shown from the queue only, its retained body gone.
pub fn queued_text(item: &QueueItem) -> String {
    report_text(
        &item.text,
        item.truncated,
        item.preview,
        item.child_id.is_some(),
        true,
    )
}

/// One item's lines, and the next step that follows them.
fn parts(
    team: &Team,
    item: &QueueItem,
    label_of: &dyn Fn(&Child) -> String,
    rest: &str,
) -> (Vec<String>, Option<&'static str>) {
    let child = item.child_id.as_deref().and_then(|id| team.child(id));
    let who = match child {
        Some(child) => format!("子「{}」（{}）", child.name, label_of(child)),
        None => "子".to_string(),
    };
    let task = child.map(|child| format!("業務: {}", child.title));
    // A turn the leader did not send: the child went on by itself, or the user asked it.
    let unasked = match item.unasked {
        true => {
            "（あなたが送った指示とは別に、子が自分で続けた作業か、ユーザーが子に直接頼んだ作業の結果です）"
        }
        false => "",
    };
    let head = format!("{PREFIX} #{}", mark_of(item));
    let retained = child.and_then(|child| child.reports.iter().find(|entry| entry.at == item.at));
    let text = match child.filter(|_| item.kind != "approval") {
        Some(_) => {
            let mut text = report_text(
                &item.text,
                item.truncated,
                item.preview,
                true,
                retained.is_none(),
            );
            if retained.is_some_and(|entry| entry.text.chars().count() > item.text.chars().count())
            {
                text.push_str(
                    "\n（保存済みの続きは read_report で読めます。保存上限があります。）",
                );
            }
            text
        }
        None => item.text.clone(),
    };
    let added = if item.unasked { "追加の" } else { "" };
    let framed = |first: String| {
        vec![
            Some(first),
            task.clone(),
            Some("---".into()),
            Some(text.clone()),
            Some("---".into()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
    };
    const LEAVE_STOPPED: &str =
        "ユーザーが止めた子には、ユーザーから指示があるまで続きの指示を送らないでください。";
    let (lines, next): (Vec<String>, Option<&'static str>) = match item.kind.as_str() {
        "report" if item.by_user => (
            framed(format!(
                "{head} {who}から{added}報告が届きました（ユーザーの全停止の時点で返答は終わっていました）{rest}{unasked}"
            )),
            Some(LEAVE_STOPPED),
        ),
        "report" => (
            framed(format!("{head} {who}から{added}報告が届きました{rest}{unasked}")),
            Some("合格なら close、直してほしい点や追加の作業は send で同じ子に送ってください。"),
        ),
        "error" => (
            framed(format!("{head} {who}がエラーで止まりました{rest}{unasked}")),
            Some(match item.no_task {
                true => "同じ作業を続けるなら spawn で任せ直してください。",
                false => "止まった子を続けるなら send で指示を送ってください（例: 「続けて」）。",
            }),
        ),
        "cancelled" if item.by_user => (
            [
                Some(format!(
                    "{head} {who}の作業を、ユーザーが全停止で止めました{rest}"
                )),
                task.clone(),
            ]
            .into_iter()
            .flatten()
            .collect(),
            Some(LEAVE_STOPPED),
        ),
        "cancelled" => (
            [
                Some(format!(
                    "{head} {who}の作業が途中で止められました（ユーザーが停止した可能性があります）{rest}"
                )),
                task.clone(),
            ]
            .into_iter()
            .flatten()
            .collect(),
            Some("止められた子を続けるなら send で指示を送ってください。"),
        ),
        "approval" => (
            [
                Some(format!("{head} {who}が承認待ちで止まっています{rest}")),
                task.clone(),
                item.approval_id.as_ref().map(|id| format!("approval_id: {id}")),
                Some(format!("操作: {}", item.text)),
            ]
            .into_iter()
            .flatten()
            .collect(),
            Some(
                "操作ごとに、子の名前（child）とその操作の approval_id を指定して approve で回答してください。許可は allow: true、拒否は allow: false と理由（message）を送ります。判断できないときは ask_user でユーザーに確認してください。",
            ),
        ),
        _ => (vec![format!("{head} {}", item.text)], None),
    };
    // Handed over before the app stopped: the leader may have taken it already.
    let mut all = Vec::new();
    if item.resent {
        all.push("（Agent Planet の再起動の前に渡しかけた報告です。すでに受け取っていれば、この内容は無視してください。）".to_string());
    }
    all.extend(lines);
    (all, next)
}

/// Items from a team's queue as one message: each item, then the next steps once. `team`
/// holds what still waits behind them.
pub fn reports_message(
    team: &Team,
    items: &[QueueItem],
    label_of: &dyn Fn(&Child) -> String,
) -> String {
    let rest = match team.queue.len() {
        0 => String::new(),
        waiting => format!("（このあとに {waiting} 件が待っています）"),
    };
    if let [item] = items {
        let (mut lines, next) = parts(team, item, label_of, &rest);
        lines.extend(next.map(str::to_string));
        return lines.join("\n");
    }
    let all: Vec<_> = items
        .iter()
        .map(|item| parts(team, item, label_of, ""))
        .collect();
    let mut next: Vec<&str> = Vec::new();
    for step in all.iter().filter_map(|(_, next)| *next) {
        if !next.contains(&step) {
            next.push(step);
        }
    }
    let mut blocks = vec![format!(
        "{PREFIX} {} 件がまとめて届きました{rest}。",
        items.len()
    )];
    blocks.extend(all.iter().map(|(lines, _)| lines.join("\n")));
    blocks.push(next.join("\n"));
    blocks.retain(|block| !block.is_empty());
    blocks.join("\n\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn team() -> Team {
        serde_json::from_value(json!({
            "id": "t", "secret": "s", "workspace": "w", "leaderId": "l",
            "children": [{ "id": "c", "name": "子1", "title": "調査", "provider": "gpt", "model": "m", "kind": "thread",
                "reports": [{ "at": 7, "kind": "report", "text": "全文の続き", "truncated": false }] }],
        }))
        .unwrap()
    }

    fn item(kind: &str, text: &str) -> QueueItem {
        let mut item = QueueItem::new(Some("c"), kind, 7, text.into());
        item.id = "abcdef0123456789".into();
        item.truncated = Some(false);
        item.preview = Some(true);
        item
    }

    #[test]
    fn a_report_says_who_it_is_from_and_points_to_the_rest() {
        let message = reports_message(&team(), &[item("report", "全文…")], &|_| {
            "モデル・低".into()
        });
        assert_eq!(
            message,
            "[Agent Desk チーム] #abcdef01 子「子1」（モデル・低）から報告が届きました\n業務: 調査\n---\n全文…\n（保存済みの続きは read_report で読めます。保存上限があります。）\n---\n合格なら close、直してほしい点や追加の作業は send で同じ子に送ってください。"
        );
    }

    #[test]
    fn batched_approvals_keep_each_id_with_its_operation() {
        let mut first = item("approval", "first");
        first.approval_id = Some("id-a".into());
        let mut second = item("approval", "second");
        second.approval_id = Some("id-b".into());
        let message = reports_message(&team(), &[first, second], &|_| "m".into());
        assert!(
            message.contains("approval_id: id-a\n操作: first"),
            "{message}"
        );
        assert!(
            message.contains("approval_id: id-b\n操作: second"),
            "{message}"
        );
    }

    #[test]
    fn reports_that_waited_together_say_the_next_steps_once() {
        let mut team = team();
        team.queue.push(item("notice", "later"));
        let mut old = item("report", "b");
        old.truncated = None;
        old.at = 99;
        old.preview = None;
        old.resent = true;
        let message = reports_message(&team, &[item("report", "a"), old], &|_| "m".into());
        assert!(message.starts_with(
            "[Agent Desk チーム] 2 件がまとめて届きました（このあとに 1 件が待っています）。\n\n"
        ));
        assert_eq!(message.matches("合格なら close").count(), 1);
        assert!(message.contains("保持対象外のため、キューに残る本文のみです"));
        assert!(message.contains("本文の省略状態は不明です"));
        assert!(message.contains("再起動の前に渡しかけた報告です"));
    }
}
