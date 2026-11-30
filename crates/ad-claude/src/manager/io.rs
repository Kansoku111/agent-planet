//! A task's terminal: its output, and what the windows showing it send.

use anyhow::anyhow;
use serde_json::{Value, json};

use super::{Cleared, Manager, State, Viewer, not_found, now_ms};
use crate::dialog::{asks_for_trust, join_screen_rows};
use crate::hooks::Activity;
use crate::launch;
use crate::pty::PtySink;
use crate::screen::Size;

/// Output as text, keeping a character cut between two reads for the next one.
#[derive(Debug, Default)]
pub(super) struct Utf8Stream {
    rest: Vec<u8>,
}

impl Utf8Stream {
    pub(super) fn push(&mut self, bytes: &[u8]) -> String {
        self.rest.extend_from_slice(bytes);
        let mut text = String::new();
        let mut taken = 0;
        while taken < self.rest.len() {
            match std::str::from_utf8(&self.rest[taken..]) {
                Ok(valid) => {
                    text.push_str(valid);
                    taken = self.rest.len();
                }
                Err(error) => {
                    let end = taken + error.valid_up_to();
                    text.push_str(&String::from_utf8_lossy(&self.rest[taken..end]));
                    taken = end;
                    // An incomplete character at the end waits for the rest.
                    let Some(bad) = error.error_len() else { break };
                    text.push('\u{fffd}');
                    taken += bad;
                }
            }
        }
        self.rest.drain(..taken);
        text
    }
}

/// Passes one process's output to the manager.
pub(super) struct Sink {
    pub(super) manager: std::sync::Weak<super::Inner>,
    pub(super) id: String,
    pub(super) generation: u64,
}

impl PtySink for Sink {
    fn data(&mut self, bytes: &[u8]) {
        if let Some(manager) = Manager::upgrade(&self.manager) {
            manager.output(&self.id, self.generation, bytes);
        }
    }

    fn exited(&mut self, code: i32) {
        if let Some(manager) = Manager::upgrade(&self.manager) {
            manager.process_exited(&self.id, self.generation, code);
        }
    }
}

impl Manager {
    /// Takes output into the screen copy and sends it on. Both happen under
    /// the lock, so a window that attaches gets a screen and a stream that
    /// line up.
    fn output(&self, id: &str, generation: u64, bytes: &[u8]) {
        let mut guard = self.state();
        let state: &mut State = &mut guard;
        let Some(live) = state.live_mut(id, generation) else {
            return;
        };
        let titles = live.screen.feed(bytes);
        let text = live.decoder.push(bytes);
        // The folder trust question runs before SessionStart, with no hook.
        // It is read off the screen: the words may be split across reads or
        // wrapped.
        let trust = live.session.is_none()
            && !live.trust_required
            && asks_for_trust(&join_screen_rows(&live.screen.screen_rows()));
        live.trust_required |= trust;
        if !text.is_empty() {
            state.broadcast(
                id,
                &json!({ "event": "termData", "terminalId": id, "data": text }),
            );
        }
        let mut renamed = false;
        if let Some(record) = state.record_mut(id) {
            for title in titles.iter().map(|title| launch::clean_title(title)) {
                if !title.is_empty() && !record.renamed && title != record.title {
                    record.title = title;
                    renamed = true;
                }
            }
        }
        if renamed {
            self.save(state);
        }
        if renamed || trust {
            self.changed(state, id);
        }
    }

    fn process_exited(&self, id: &str, generation: u64, code: i32) {
        let mut guard = self.state();
        let state: &mut State = &mut guard;
        let closing = state.closing;
        let Some(live) = state.live_mut(id, generation) else {
            if let Some(exited) = state.leaving.remove(&generation) {
                exited.send_replace(true);
            }
            return;
        };
        live.alive = false;
        live.exit_code = Some(code);
        super::prompts::end(live, None);
        let cut_off = live.activity != Activity::Idle;
        live.lease = None;
        let replacing = live.replacing;
        let being_replaced = if replacing { ", being replaced" } else { "" };
        tracing::info!("terminal {id}: Claude Code exited (code {code}{being_replaced})");
        self.delete_mcp_file(id);
        live.exited.send_replace(true);
        if cut_off && !closing {
            self.options().host.turn_ended();
        }
        if !closing && state.record(id).is_some() {
            self.refresh_score(id);
        }
        // Restarted for a new model: not shown as ended in between.
        if !replacing {
            self.changed(state, id);
        }
    }

    /// Shows a task to a window: starts (resumes) Claude Code when it has not
    /// run since the app started, and returns the current screen. From here on
    /// the window gets the output (`termData`).
    pub fn attach(&self, id: &str, viewer: Viewer, size: Size) -> anyhow::Result<Value> {
        self.attach_cleared(id, viewer, size, None)
    }

    /// [`Manager::attach`] for a team's leader that is to be started, which needs what
    /// [`Manager::clear_start`] gave.
    pub fn attach_cleared(
        &self,
        id: &str,
        viewer: Viewer,
        size: Size,
        cleared: Option<Cleared>,
    ) -> anyhow::Result<Value> {
        let mut guard = self.state();
        let state: &mut State = &mut guard;
        state.record(id).ok_or_else(not_found)?;
        state.refuse_preparing(id)?;
        if !state.live.contains_key(id) {
            // A task whose work moved on is not started again.
            state.refuse_handed_over(id)?;
            self.start(state, id, size, None, cleared)?;
            self.changed(state, id);
        }
        let key = viewer.key;
        if let Some(live) = state.live.get_mut(id) {
            live.sizes.insert(key, size);
        }
        self.control(state, id, key);
        let live = state
            .live
            .get_mut(id)
            .ok_or_else(|| anyhow!("Claude Code が動いていません"))?;
        let snapshot = live.screen.serialize();
        let size = live.size;
        state
            .viewers
            .entry(id.to_string())
            .or_default()
            .insert(key, viewer);
        let record = state.record(id).ok_or_else(not_found)?;
        Ok(json!({
            "snapshot": snapshot,
            "terminal": self.summary_of(state, record),
            "size": { "cols": size.cols, "rows": size.rows },
        }))
    }

    pub fn detach(&self, id: &str, viewer: u64) {
        if let Some(viewers) = self.state().viewers.get_mut(id) {
            viewers.remove(&viewer);
        }
    }

    /// A window went away.
    pub fn drop_viewer(&self, viewer: u64) {
        self.inner.watchers.drop_viewer(viewer);
        let mut state = self.state();
        for viewers in state.viewers.values_mut() {
            viewers.remove(&viewer);
        }
        for live in state.live.values_mut() {
            live.sizes.remove(&viewer);
            if live.controller == Some(viewer) {
                live.controller = None;
            }
        }
    }

    /// The terminal takes the size of the window that used it last.
    fn control(&self, state: &mut State, id: &str, viewer: u64) {
        let Some(live) = state.live.get_mut(id) else {
            return;
        };
        live.controller = Some(viewer);
        let Some(size) = live.sizes.get(&viewer).copied() else {
            return;
        };
        if !live.alive || size == live.size {
            return;
        }
        live.size = size;
        if let Err(error) = live.process.resize(size.cols, size.rows) {
            tracing::warn!("terminal {id}: cannot resize: {error}");
        }
        live.screen.resize(size);
        live.redraw += 1;
        let (generation, redraw) = (live.generation, live.redraw);
        state.broadcast(
            id,
            &json!({ "event": "termSize", "terminalId": id,
                "size": { "cols": size.cols, "rows": size.rows } }),
        );
        // Windows' console rewraps its old screen on a resize and leaves stray
        // lines in Claude Code's view; Ctrl+L makes it draw the screen again.
        let weak = self.weak();
        let delay = self.timing().redraw_delay;
        let id = id.to_string();
        self.inner.runtime.spawn(async move {
            tokio::time::sleep(delay).await;
            let Some(manager) = Manager::upgrade(&weak) else {
                return;
            };
            let mut state = manager.state();
            if let Some(live) = state.live_mut(&id, generation)
                && live.alive
                && live.redraw == redraw
            {
                let _ = live.process.write(b"\x0c");
            }
        });
    }

    /// Keys and pastes from a window. `reply` marks its terminal answering a
    /// query from Claude Code (cursor position and the like): only the window
    /// in control answers, or Claude would get every answer twice.
    pub fn input(&self, id: &str, viewer: u64, data: &str, reply: bool) -> bool {
        let mut guard = self.state();
        self.type_into(&mut guard, id, viewer, data, reply)
    }

    fn type_into(&self, state: &mut State, id: &str, viewer: u64, data: &str, reply: bool) -> bool {
        if !state.live.get(id).is_some_and(|live| live.alive) {
            return false;
        }
        if data.is_empty() || state.refuse_handed_over(id).is_err() {
            return false;
        }
        if !reply {
            state.call_off_switch(id);
        }
        let Some(live) = state.live.get_mut(id) else {
            return false;
        };
        if reply {
            if live
                .controller
                .is_some_and(|controller| controller != viewer)
            {
                return false;
            }
        } else {
            live.input_ms = now_ms();
            live.user_input_ms = live.input_ms;
            live.dialog_revision += 1;
            if live.controller != Some(viewer) {
                self.control(state, id, viewer);
            }
        }
        state
            .live
            .get(id)
            .is_some_and(|live| live.process.write(data.as_bytes()).is_ok())
    }

    /// Stops what Claude Code is doing (Esc). It runs no Stop hook for an
    /// interruption, so the end is looked for (see `settle`).
    pub fn interrupt(&self, id: &str, viewer: u64) -> bool {
        let mut guard = self.state();
        if !self.type_into(&mut guard, id, viewer, "\x1b", false) {
            return false;
        }
        if let Some(live) = guard.live.get(id) {
            self.settle_after_esc(id, live.generation);
        }
        true
    }

    /// The size that fits a window. `claim` makes the terminal take it;
    /// without, it is kept for when that window types next.
    pub fn resize(&self, id: &str, viewer: u64, size: Size, claim: bool) {
        let mut guard = self.state();
        if guard.refuse_preparing(id).is_err() {
            return;
        }
        let Some(live) = guard.live.get_mut(id) else {
            return;
        };
        live.sizes.insert(viewer, size);
        if claim || live.controller == Some(viewer) {
            self.control(&mut guard, id, viewer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_cut_between_reads_are_kept_whole() {
        let mut stream = Utf8Stream::default();
        let bytes = "ab漢字🎉".as_bytes();
        let mut out = String::new();
        for byte in bytes {
            out.push_str(&stream.push(std::slice::from_ref(byte)));
        }
        assert_eq!(out, "ab漢字🎉");
        assert_eq!(stream.push(b"x\xffy\xe6"), "x\u{fffd}y");
        assert_eq!(stream.push(b"\xbc\xa2z"), "漢z");
        assert_eq!(stream.push(b"\xe6q"), "\u{fffd}q");
    }
}
