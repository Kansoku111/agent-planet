//! What Claude Code asks the user: the choices on its screen, and
//! AskUserQuestion's questions from the hook.

use std::sync::Weak;

use anyhow::bail;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use super::{Event, Inner, Live, Manager, State, not_found, now_ms, same_secret};
use crate::dialog::{DialogOption, identity_lines, join_screen_rows, parse_dialog};
use crate::hooks::Activity;
use crate::questions::{self, Question};

const STALE_SCREEN: &str = "Claude Code の画面が変わりました。もう一度確かめてください";
const BAD_TEXT: &str = "回答は制御文字を含まない8000文字以内のテキストにしてください";
const TEXT_MAX: usize = 8000;

/// Questions waiting for the user.
pub(super) struct Pending {
    id: String,
    /// The tool's input, sent back with the answers.
    input: Value,
    questions: Vec<Question>,
    decision: oneshot::Sender<Option<Value>>,
}

/// Ends the waiting questions: `None` leaves them to Claude Code's own dialog.
pub(super) fn end(live: &mut Live, decision: Option<Value>) {
    if let Some(pending) = live.question.take() {
        let _ = pending.decision.send(decision);
    }
}

/// The question Claude Code shows (an approval, a question), for the chat view.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Dialog {
    /// Changes when the question or anything typed changes.
    pub dialog_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub questions: Option<Vec<Question>>,
    pub text: Vec<String>,
    pub options: Vec<DialogOption>,
    pub screen: String,
}

/// The user's answer to questions asked through the hook.
#[derive(Debug, Clone)]
pub struct Answer {
    /// Question text to answer.
    pub answers: Value,
    /// Dismissed without answering.
    pub decline: bool,
}

/// One explicit action on a dialog read off the screen.
#[derive(Debug, Clone, Copy)]
pub enum Reply<'a> {
    /// A key by name: up, down, left, right, tab, space, enter, escape.
    Key(&'a str),
    /// Text for an input field.
    Text(&'a str),
}

/// A question the hook waits on. Dropping it before the decision (Claude Code
/// ended the hook: answered or cancelled there) gives the question up.
pub struct QuestionTicket {
    manager: Weak<Inner>,
    task: String,
    question: String,
    decision: oneshot::Receiver<Option<Value>>,
    decided: bool,
}

impl QuestionTicket {
    /// What the hook tells Claude Code; `None` leaves it to Claude Code's own
    /// dialog.
    pub async fn wait(mut self) -> Option<Value> {
        let decision = (&mut self.decision).await.unwrap_or(None);
        self.decided = true;
        decision
    }
}

impl Drop for QuestionTicket {
    fn drop(&mut self) {
        if !self.decided
            && let Some(manager) = Manager::upgrade(&self.manager)
        {
            manager.abandon_question(&self.task, &self.question);
        }
    }
}

fn dialog_of(state: &State, id: &str) -> Option<Dialog> {
    let live = state
        .live
        .get(id)
        .filter(|live| live.alive && live.activity == Activity::Approval)?;
    if let Some(pending) = &live.question {
        // The questions as Claude asked them: no screen to read.
        return Some(Dialog {
            dialog_id: pending.id.clone(),
            questions: Some(pending.questions.clone()),
            text: Vec::new(),
            options: Vec::new(),
            screen: String::new(),
        });
    }
    let lines = join_screen_rows(&live.screen.screen_rows());
    let screen = lines.join("\n").trim().to_string();
    if screen.is_empty() {
        return None;
    }
    // Screens for typing text or picking several have no numbered list; they
    // stay answerable with keys, without guessing at an answer.
    let parsed = parse_dialog(&lines).unwrap_or_default();
    let identity = json!([live.secret, live.dialog_revision, identity_lines(&lines)]);
    let dialog_id = Sha256::digest(identity.to_string())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Some(Dialog {
        dialog_id,
        questions: None,
        text: parsed.text,
        options: parsed.options,
        screen,
    })
}

impl Manager {
    /// The question Claude Code waits on, `None` when it waits on none.
    pub fn dialog(&self, id: &str) -> anyhow::Result<Option<Dialog>> {
        let state = self.state();
        state.record(id).ok_or_else(not_found)?;
        Ok(dialog_of(&state, id))
    }

    /// Types into the dialog the user saw, if it is still on the screen.
    fn answer_screen(
        &self,
        id: &str,
        dialog_id: Option<&str>,
        keys: impl FnOnce(&Dialog, &Live) -> anyhow::Result<String>,
    ) -> anyhow::Result<()> {
        let mut guard = self.state();
        let state: &mut State = &mut guard;
        state.record(id).ok_or_else(not_found)?;
        state.refuse_handed_over(id)?;
        state.call_off_switch(id);
        if !state.live.get(id).is_some_and(|live| live.alive) {
            bail!("質問への操作中です。表示の更新を待ってください");
        }
        let dialog = dialog_of(state, id)
            .filter(|dialog| dialog_id.is_none_or(|seen| seen == dialog.dialog_id));
        let (Some(dialog), Some(live)) = (dialog, state.live.get_mut(id)) else {
            bail!(STALE_SCREEN);
        };
        let keys = keys(&dialog, live)?;
        // Used up before writing: two clicks on one question cannot both
        // answer it.
        live.dialog_revision += 1;
        live.input_ms = now_ms();
        live.user_input_ms = live.input_ms;
        live.process.write(keys.as_bytes())?;
        Ok(())
    }

    /// Picks an entry of a list by its number, as typing it does. `label` is
    /// the entry the user saw: when the screen moved on, nothing is picked.
    pub fn choose(
        &self,
        id: &str,
        key: &str,
        label: &str,
        dialog_id: Option<&str>,
    ) -> anyhow::Result<()> {
        self.answer_screen(id, dialog_id, |dialog, _| {
            let option = dialog
                .options
                .iter()
                .find(|option| option.key == key && option.label == label);
            match option {
                Some(option) => Ok(option.key.clone()),
                None => bail!(STALE_SCREEN),
            }
        })
    }

    /// One key, or text into an input field, bound to the screen the user saw.
    pub fn respond(&self, id: &str, dialog_id: &str, reply: Reply) -> anyhow::Result<()> {
        if dialog_id.is_empty() {
            bail!("質問を読み直してください");
        }
        let key = match reply {
            Reply::Key(key) => Some(match key {
                "up" => "\x1b[A",
                "down" => "\x1b[B",
                "left" => "\x1b[D",
                "right" => "\x1b[C",
                "tab" => "\t",
                "space" => " ",
                "enter" => "\r",
                "escape" => "\x1b",
                _ => bail!("未対応の質問操作です"),
            }),
            Reply::Text(text) => {
                if text.trim().is_empty()
                    || text.chars().count() > TEXT_MAX
                    || text.chars().any(questions::is_forbidden_control)
                {
                    bail!(BAD_TEXT);
                }
                None
            }
        };
        self.answer_screen(id, Some(dialog_id), |_, live| match (key, reply) {
            (Some(key), _) => Ok(key.to_string()),
            (None, Reply::Text(text)) => {
                if live.screen.bracketed_paste() {
                    Ok(format!("\x1b[200~{text}\x1b[201~"))
                } else if text.contains('\n') {
                    bail!("この入力欄には複数行を送れません。一行で回答してください")
                } else {
                    Ok(text.to_string())
                }
            }
            (None, Reply::Key(_)) => bail!("未対応の質問操作です"),
        })?;
        // Esc on a question can end the turn without a hook.
        if matches!(reply, Reply::Key("escape"))
            && let Some(live) = self.state().live.get(id)
        {
            self.settle_after_esc(id, live.generation);
        }
        Ok(())
    }

    /// AskUserQuestion's questions, from the question hook. `None` when the
    /// report is not from the task's current Claude Code or the questions
    /// cannot be shown (its own dialog asks them).
    pub fn ask_question(&self, id: &str, secret: &str, input: &Value) -> Option<QuestionTicket> {
        let mut guard = self.state();
        let state: &mut State = &mut guard;
        let title = state.record(id)?.title.clone();
        let live = state
            .live
            .get_mut(id)
            .filter(|live| live.alive && same_secret(secret, &live.secret))?;
        let questions = questions::questions_from(input)?;
        end(live, None);
        let (decision, receiver) = oneshot::channel();
        let question = uuid::Uuid::new_v4().to_string();
        live.question = Some(Pending {
            id: question.clone(),
            input: input.clone(),
            questions,
            decision,
        });
        let before = live.activity;
        live.activity = Activity::Approval;
        self.changed(state, id);
        if before != Activity::Approval {
            self.options().host.event(Event::ApprovalNeeded {
                id: id.to_string(),
                title,
            });
        }
        Some(QuestionTicket {
            manager: self.weak(),
            task: id.to_string(),
            question,
            decision: receiver,
            decided: false,
        })
    }

    /// Claude Code ended the question hook: answered there (PostToolUse
    /// follows) or cancelled with Esc, which ends the turn without a hook.
    fn abandon_question(&self, id: &str, question: &str) {
        let mut guard = self.state();
        let state: &mut State = &mut guard;
        let Some(live) = state.live.get_mut(id) else {
            return;
        };
        if live.question.as_ref().is_none_or(|q| q.id != question) {
            return;
        }
        end(live, None);
        if live.alive && live.activity == Activity::Approval {
            live.activity = Activity::Running;
            live.running_ms = now_ms();
            let generation = live.generation;
            self.changed(state, id);
            self.settle_after_esc(id, generation);
        }
    }

    /// Answers (or dismisses) the questions shown in chat.
    pub fn answer_question(&self, id: &str, dialog_id: &str, answer: Answer) -> anyhow::Result<()> {
        let mut guard = self.state();
        let state: &mut State = &mut guard;
        state.record(id).ok_or_else(not_found)?;
        state.refuse_handed_over(id)?;
        state.call_off_switch(id);
        let live = state.live.get_mut(id).filter(|live| live.alive);
        let Some(live) = live.filter(|live| {
            live.question
                .as_ref()
                .is_some_and(|question| question.id == dialog_id)
        }) else {
            bail!("質問が変わりました。表示を確かめてください");
        };
        let decision = match &live.question {
            // Not an interruption: Claude goes on, and can ask again.
            _ if answer.decline => questions::deny(),
            Some(pending) => {
                let answers = questions::checked_answers(&pending.questions, &answer.answers)
                    .map_err(anyhow::Error::msg)?;
                questions::allow(&pending.input, answers)
            }
            None => bail!("質問が変わりました。表示を確かめてください"),
        };
        end(live, Some(decision));
        live.dialog_revision += 1;
        live.input_ms = now_ms();
        live.user_input_ms = live.input_ms;
        if live.activity == Activity::Approval {
            live.activity = Activity::Running;
        }
        self.changed(state, id);
        Ok(())
    }
}
