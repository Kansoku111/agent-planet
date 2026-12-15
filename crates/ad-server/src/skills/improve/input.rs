//! Only the improvement material interprets these envelopes. A saved request or steer
//! can be an app message even in the main conversation, and vice versa in a child.

use crate::presets::protocol::PROMPT_MARK;
use crate::teams::prompts::PREFIX;

#[derive(PartialEq, Eq)]
pub(super) enum Source {
    User,
    Addition,
    Reference,
}

pub(super) struct Input<'a> {
    pub text: &'a str,
    pub source: Source,
    /// Only this part can name a skill; a copied conversation may follow a real call.
    pub skill_text: &'a str,
}

// Claude Code's bracketed paste (presets/protocol::matches_prompt) can wrap a human's
// own words too. Only peel a matching pair of outer lines, allowing CRLF as well.
fn pasted(text: &str) -> Option<&str> {
    let (open, body) = text.split_once('\n')?;
    let (body, close) = body.rsplit_once('\n')?;
    let id = open
        .trim_end()
        .strip_prefix("<pasted_content id=\"")?
        .strip_suffix("\">")?;
    (!id.is_empty()
        && id.len() <= 32
        && id.bytes().all(|c| c.is_ascii_hexdigit())
        && close.strip_prefix("</") == open.trim_end().strip_prefix('<'))
    .then(|| body.trim())
}

// web/src/thread-transcript.ts has no end marker. A new request can precede or follow
// the copied conversation, so neither count the block nor discard it.
fn before_transcript(text: &str) -> Option<&str> {
    let mut lines = text.lines().map(str::trim);
    // A command can share the title's line: `/name # title`.
    lines.find(|line| *line == "#" || line.starts_with("# ") || line.contains(" # "))?;
    lines.find(|line| line.starts_with("- 作業フォルダ:"))?;
    lines.find(|line| matches!(*line, "## ユーザー" | "## バックグラウンド作業からの知らせ"))?;
    Some(text.split_once('#')?.0)
}

// presets/protocol::prepare_prompt joins paragraphs, but the instruction itself can
// contain blank lines. Stop at the last generated boundary, not the next blank line.
fn instruction(text: &str) -> Option<&str> {
    let (_, rest) = text.split_once("\n利用者の追加指示（最優先。これ以外の要求を広げない）:")?;
    let end = [
        "\n重大な未決事項があれば status を needs_input",
        "\n対象や背景が分からず依頼を作れない場合のみ status を needs_input",
    ]
    .iter()
    .filter_map(|marker| rest.rfind(marker))
    .max()?;
    Some(rest[..end].trim())
}

fn automatic(text: &str, first: &str) -> bool {
    // teams/prompts, teams/tools and teams/report (including re-delivery after restart).
    const RESENT: &str = "（Agent Planet の再起動の前に渡しかけた報告です。すでに受け取っていれば、この内容は無視してください。）";
    const CHILD_RESUME: &str = "[Agent Desk] 一時的なエラーで作業が止まったため、自動で再開しました。止まったところから続けてください。";
    let report = text.strip_prefix(RESENT).unwrap_or(text).trim_start();
    if let Some(rest) = report.strip_prefix(PREFIX) {
        return rest.starts_with(" #")
            || rest.trim_start().starts_with("You are the child agent \"")
            || rest
                .trim_start()
                .split_once(" 件がまとめて届きました")
                .is_some_and(|(n, _)| n.parse::<usize>().is_ok());
    }
    first == "[リーダーから]"
        || first.starts_with("# Task from the team leader: ")
        || text == crate::ops::update::resume::TEXT
        || text == CHILD_RESUME
        || first.starts_with(
            "This session is being continued from a previous conversation that ran out of context.",
        )
        || (first.starts_with(
            "[Context from Agent Planet] This conversation continues in a new session",
        ) && text.contains("\n[Agent Desk] ユーザーがリーダーをあなたに切り替えました。"))
}

/// None for empty or purely automatic messages. Unknown envelopes are evidence to
/// check in the original conversation, not proof that a user made another request.
pub(super) fn classify(raw: &str) -> Option<Input<'_>> {
    let text = raw.trim();
    let text = if text.starts_with("<pasted_content id=") {
        pasted(text).unwrap_or(text)
    } else {
        text
    };
    let first = text.lines().next()?;
    if automatic(text, first) {
        return None;
    }
    let (text, source) = if first == PROMPT_MARK {
        // A retry after a failed first send can append the user's reply after the
        // worker brief (presets/actions and presets/lifecycle::first_message).
        let (_, reply) = text.rsplit_once(
            "\n未選択の場合は検証未実行です。自分で必要な確認は省略しないでください。",
        )?;
        (reply.trim(), Source::Addition)
    } else if let Some((kind, _)) = first
        .strip_prefix("[Agent Desk: ")
        .and_then(|s| s.strip_suffix(']'))
        .and_then(|s| s.split_once(" / "))
    {
        match kind {
            "引き継ぎ" | "子に委託の結果" | "独立レビューの結果" => {
                return None;
            }
            "子に委託" | "独立レビュー" => match instruction(text) {
                Some("なし") => return None,
                Some(added) => (added, Source::Addition),
                None => (text, Source::Reference),
            },
            _ => (text, Source::Reference),
        }
    } else if first.starts_with(PREFIX)
        || first.starts_with("<pasted_content id=")
        || first.starts_with("[Agent Desk]")
        || first.starts_with("[Agent Desk: ")
    {
        (text, Source::Reference)
    } else {
        (text, Source::User)
    };
    let (source, skill_text) = if source == Source::Reference {
        (source, "")
    } else if let Some(prefix) = before_transcript(text) {
        (Source::Reference, prefix)
    } else {
        (source, text)
    };
    (!text.is_empty()).then_some(Input {
        text,
        source,
        skill_text,
    })
}
