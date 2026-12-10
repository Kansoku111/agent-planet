//! Typing a message (or a file's path) into Claude Code from outside the
//! terminal screen.

use std::sync::Weak;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use tokio::sync::{mpsc, oneshot};

use super::{Inner, Live, Manager, now_ms};
use crate::hooks::Activity;

const NOT_RUNNING: &str = "Claude Code が動いていません";
const TRUST_REQUIRED: &str = "ターミナルで作業フォルダーの信頼確認に回答してください。";
const STATE_UNKNOWN: &str = "Claude Code への送信状態が不明です。再起動してから送信してください。";
const STILL_UNKNOWN: &str = "前回の送信状態が不明です。再起動してから送信してください。";

/// One message waiting to be typed.
pub(super) struct Message {
    text: String,
    delivered: oneshot::Sender<anyhow::Result<()>>,
}

/// Bracketed paste's start and end, which a pasted message must not contain:
/// one inside it would end the paste early and type the rest as keys. Removed
/// until none is left: taking one out can join the parts of another
/// (`\x1b[20\x1b[201~1~`).
fn without_paste_marks(text: &str) -> String {
    let mut text = text.to_string();
    loop {
        let cleaned = text.replace("\x1b[200~", "").replace("\x1b[201~", "");
        if cleaned == text {
            return text;
        }
        text = cleaned;
    }
}

/// A message the app put together, with what models wrote in it (a child's report, a
/// carried over history): no control characters but line breaks and tabs. Typed into the
/// terminal, an ESC sequence or a carriage return would be keys, not text: they could send
/// the message early or change the permission mode (Shift+Tab is `ESC [ Z`). What the user
/// types themselves goes as it is.
fn app_text(text: &str) -> String {
    text.chars()
        .filter(|&ch| ch == '\n' || ch == '\t' || !ch.is_control())
        .collect()
}

/// The pause before Enter: Enter right after a paste can be taken as part of
/// it, and Claude Code needs longer for a long paste or an image path.
fn enter_pause(text: &str, base: Duration, longest: Duration) -> Duration {
    let units = text.encode_utf16().count() as u64;
    base + Duration::from_millis(units / 10).min(longest)
}

impl Manager {
    /// Runs `work` on the process of that start while it can still take input.
    fn with_current<T>(
        &self,
        id: &str,
        generation: u64,
        work: impl FnOnce(&mut Live) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut state = self.state();
        let closing = state.closing;
        let live = state
            .live_mut(id, generation)
            .filter(|live| live.alive && !live.stop_requested && !live.replacing && !closing)
            .ok_or_else(|| anyhow!(NOT_RUNNING))?;
        if live.trust_required {
            bail!(TRUST_REQUIRED);
        }
        work(live)
    }

    /// Waits until Claude Code has its input box up: what is pasted while it
    /// still starts is dropped, so a message sent right after a task opened was
    /// lost. Returns which start is ready.
    async fn when_ready(&self, id: &str) -> anyhow::Result<u64> {
        let mut generation = None;
        loop {
            {
                let state = self.state();
                let live = state.live.get(id).ok_or_else(|| anyhow!(NOT_RUNNING))?;
                if live.trust_required {
                    bail!(TRUST_REQUIRED);
                }
                if !live.alive || *generation.get_or_insert(live.generation) != live.generation {
                    bail!(NOT_RUNNING);
                }
                let now = Instant::now();
                let ready = match live.session {
                    Some(session) => now.duration_since(session) >= self.timing().ready_delay,
                    None => now.duration_since(live.started) >= self.timing().ready_fallback,
                };
                if ready {
                    return Ok(live.generation);
                }
            }
            tokio::time::sleep(self.timing().ready_poll).await;
        }
    }

    /// Pastes a message (keeping its line breaks) and presses Enter. Returns
    /// once Enter is pressed. Messages to one task are typed one at a time, in
    /// the order sent.
    pub async fn send_message(&self, id: &str, text: String) -> anyhow::Result<()> {
        self.take_up(id)?;
        let generation = self.when_ready(id).await?;
        self.queue_message(id, generation, text).await
    }

    /// [`Self::send_message`] for a message the app put together: see [`app_text`].
    pub async fn send_app_message(&self, id: &str, text: &str) -> anyhow::Result<()> {
        self.send_message(id, app_text(text)).await
    }

    /// Sends the carried over work to a switch's new task, hidden or not. `guard` runs
    /// once Claude Code can take a message, before anything is typed: the switch is given
    /// up when it fails. The work is the app's text ([`app_text`]).
    pub async fn send_for_switch(
        &self,
        id: &str,
        text: String,
        guard: impl FnOnce() -> anyhow::Result<()> + Send,
    ) -> anyhow::Result<()> {
        let generation = self.when_ready(id).await?;
        guard()?;
        self.queue_message(id, generation, app_text(&text)).await
    }

    /// The user (or a team) works in the task: refused where its work moved on, and a
    /// switch from it is called off.
    fn take_up(&self, id: &str) -> anyhow::Result<()> {
        let mut state = self.state();
        state.refuse_handed_over(id)?;
        state.call_off_switch(id);
        Ok(())
    }

    async fn queue_message(&self, id: &str, generation: u64, text: String) -> anyhow::Result<()> {
        let (delivered, delivery) = oneshot::channel();
        {
            let mut state = self.state();
            let live = state
                .live_mut(id, generation)
                .ok_or_else(|| anyhow!(NOT_RUNNING))?;
            let queue = live.messages.get_or_insert_with(|| {
                let (queue, waiting) = mpsc::unbounded_channel();
                self.inner.runtime.spawn(type_messages(
                    self.weak(),
                    id.to_string(),
                    generation,
                    waiting,
                ));
                queue
            });
            let _ = queue.send(Message { text, delivered });
        }
        delivery.await.unwrap_or_else(|_| Err(anyhow!(NOT_RUNNING)))
    }

    /// Types one message, then presses Enter again while Claude Code stays
    /// idle: now and then it does not take the first.
    async fn type_message(&self, id: &str, generation: u64, message: Message) {
        let Message { text, delivered } = message;
        // Once the text may be in the input box, a failure leaves it there.
        let mut attempted = false;
        let timing = self.timing().clone();
        let typed = async {
            self.with_current(id, generation, |live| {
                if live.send_blocked {
                    bail!(STILL_UNKNOWN);
                }
                if !text.is_empty() {
                    attempted = true;
                    let keys = if live.screen.bracketed_paste() {
                        format!("\x1b[200~{}\x1b[201~", without_paste_marks(&text))
                    } else {
                        text.clone()
                    };
                    live.input_ms = now_ms();
                    live.process.write(keys.as_bytes())?;
                }
                Ok(())
            })?;
            tokio::time::sleep(enter_pause(&text, timing.send_enter, timing.send_enter_max)).await;
            self.with_current(id, generation, |live| {
                live.dialog_revision += 1;
                Ok(live.process.write(b"\r")?)
            })
        }
        .await;
        if let Err(error) = typed {
            let error = if attempted {
                if let Some(live) = self.state().live_mut(id, generation) {
                    live.send_blocked = true;
                }
                anyhow!(STATE_UNKNOWN)
            } else {
                error
            };
            let _ = delivered.send(Err(error));
            return;
        }
        let _ = delivered.send(Ok(()));
        // The queue waits for these too, so a late Enter never lands in the
        // next message's input box. The first one counts as delivery.
        for _ in 0..timing.send_retries {
            let idle = |live: &mut Live| Ok(live.activity == Activity::Idle);
            if !self.with_current(id, generation, idle).unwrap_or(false) {
                return;
            }
            tokio::time::sleep(timing.send_retry).await;
            let pressed = self.with_current(id, generation, |live| {
                let idle = live.activity == Activity::Idle;
                if idle {
                    live.process.write(b"\r")?;
                }
                Ok(idle)
            });
            if !pressed.unwrap_or(false) {
                return;
            }
        }
    }

    /// Presses Enter, for a pasted message Claude Code did not take.
    pub fn press_enter(&self, id: &str) -> anyhow::Result<()> {
        self.take_up(id)?;
        let mut state = self.state();
        if let Some(live) = state
            .live
            .get_mut(id)
            .filter(|live| live.alive && !live.trust_required)
        {
            live.dialog_revision += 1;
            live.process.write(b"\r")?;
        }
        Ok(())
    }

    /// Types a file's path into Claude Code (an image from the window).
    pub async fn insert_path(&self, id: &str, file: &str) -> anyhow::Result<()> {
        self.take_up(id)?;
        let generation = self.when_ready(id).await?;
        let path = if file.chars().any(char::is_whitespace) {
            format!("\"{file}\"")
        } else {
            file.to_string()
        };
        self.with_current(id, generation, |live| {
            let keys = if live.screen.bracketed_paste() {
                format!("\x1b[200~{path} \x1b[201~")
            } else {
                format!("{path} ")
            };
            live.dialog_revision += 1;
            Ok(live.process.write(keys.as_bytes())?)
        })
    }
}

/// Types the messages of one start of a task in order. Ends when that start is
/// gone.
async fn type_messages(
    manager: Weak<Inner>,
    id: String,
    generation: u64,
    mut waiting: mpsc::UnboundedReceiver<Message>,
) {
    while let Some(message) = waiting.recv().await {
        let Some(manager) = Manager::upgrade(&manager) else {
            return;
        };
        manager.type_message(&id, generation, message).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_waits_longer_before_enter() {
        let base = Duration::from_millis(150);
        let longest = Duration::from_millis(1500);
        assert_eq!(enter_pause("", base, longest), base);
        assert_eq!(
            enter_pause(&"a".repeat(1000), base, longest),
            Duration::from_millis(250)
        );
        assert_eq!(
            enter_pause(&"a".repeat(100_000), base, longest),
            Duration::from_millis(1650)
        );
        assert_eq!(without_paste_marks("a\x1b[201~b\x1b[200~c"), "abc");
    }

    #[test]
    fn marks_inside_marks_are_all_taken_out() {
        assert_eq!(without_paste_marks("a\x1b[20\x1b[201~1~b"), "ab");
        let nested = without_paste_marks("\x1b[2\x1b[20\x1b[200~0~1~x");
        assert!(!nested.contains("\x1b[200~") && !nested.contains("\x1b[201~"));
        assert_eq!(nested, "\x1b[21~x");
    }

    #[test]
    fn the_apps_text_keeps_lines_and_tabs_and_drops_keys() {
        let text = "報告:\r\n\tOK\x1b[Z\x1b[20\x1b[201~1~\x1b\r\x03\u{9b}end";
        assert_eq!(app_text(text), "報告:\n\tOK[Z[20[201~1~end");
    }
}
