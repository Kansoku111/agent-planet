//! Stops pathological tool arguments while they stream (the old app's
//! `server/siwc-stream-guard.js`).
//!
//! Two shapes were observed from GPT models, both of which keep sending data for
//! tens of minutes, so the idle timeout never fires:
//!
//! - JSON padding: endless whitespace outside strings. Not retried, because the
//!   same request produced it again.
//! - A repetition loop: one short unit repeated (`}]} ` for 181k characters, or
//!   tens of thousands of `\n` inside a string). The backend itself cut every
//!   observed loop after 3-37 minutes and that was retried, so stopping early
//!   is retried too.
//!
//! Arguments are never truncated and a partial call is never executed. The
//! limits (in UTF-16 units, like the original) were chosen by replaying 152,778
//! logged calls: only real loops were flagged.

use std::collections::HashMap;

use crate::error::{ErrorKind, ProviderError};

pub const ARGUMENT_WHITESPACE_LIMIT: usize = 8192;
pub const ARGUMENT_REPEAT_WINDOW: usize = 32768;
pub const ARGUMENT_RUNAWAY: &str = "SIWC_TOOL_ARGUMENT_RUNAWAY";
pub const ARGUMENT_REPEAT: &str = "SIWC_TOOL_ARGUMENT_REPEAT";

const MAX_PERIOD: usize = 64;
const CHECK_EVERY: usize = 4096;
/// A loop is not always exact: one turned `\u001b[0m` into `\u001b[0b` twice
/// in 76,000 characters. A tail that matches itself one unit later in all but
/// this many places (0.1% of the window) is still one unit repeated.
const SLIPS: usize = 32;

#[derive(Default)]
struct Call {
    quoted: bool,
    escaped: bool,
    padding: usize,
    tail: Vec<u16>,
    since_check: usize,
}

/// Watches the argument deltas of one response.
#[derive(Default)]
pub struct ArgumentGuard {
    calls: HashMap<u64, Call>,
}

fn mismatches(tail: &[u16], period: usize) -> usize {
    tail.iter()
        .skip(period)
        .zip(tail.iter())
        .filter(|(a, b)| a != b)
        .take(SLIPS + 1)
        .count()
}

/// The repeating unit's length when `tail` is one short unit repeated, else 0.
/// A run of one character stays allowed.
fn repeating_period(tail: &[u16]) -> usize {
    if mismatches(tail, 1) <= SLIPS {
        return 0;
    }
    (2..=MAX_PERIOD)
        .find(|&period| mismatches(tail, period) <= SLIPS)
        .unwrap_or(0)
}

impl ArgumentGuard {
    /// Feeds one argument delta of the call at `output_index`.
    pub fn observe(&mut self, output_index: u64, delta: &str) -> Result<(), ProviderError> {
        let call = self.calls.entry(output_index).or_default();
        for c in delta.chars() {
            if call.quoted {
                if call.escaped {
                    call.escaped = false;
                } else if c == '\\' {
                    call.escaped = true;
                } else if c == '"' {
                    call.quoted = false;
                }
                call.padding = 0;
            } else if c == '"' {
                call.quoted = true;
                call.padding = 0;
            } else if matches!(c, ' ' | '\t' | '\n' | '\r') {
                call.padding += 1;
                if call.padding > ARGUMENT_WHITESPACE_LIMIT {
                    return Err(ProviderError::new(
                        ErrorKind::ArgumentRunaway,
                        format!(
                            "{ARGUMENT_RUNAWAY}: ツール引数で空白のみの出力が続いたため停止しました。自動再送は行いません。"
                        ),
                    ));
                }
            } else {
                call.padding = 0;
            }
        }
        let before = call.tail.len();
        call.tail.extend(delta.encode_utf16());
        call.since_check += call.tail.len() - before;
        if call.tail.len() > ARGUMENT_REPEAT_WINDOW {
            call.tail.drain(..call.tail.len() - ARGUMENT_REPEAT_WINDOW);
        }
        if call.tail.len() < ARGUMENT_REPEAT_WINDOW || call.since_check < CHECK_EVERY {
            return Ok(());
        }
        call.since_check = 0;
        match repeating_period(&call.tail) {
            0 => Ok(()),
            period => Err(ProviderError::new(
                ErrorKind::Transport,
                // The English part lets a reader that only has the text (the
                // agent loop's rules) see that this one is retried.
                format!(
                    "{ARGUMENT_REPEAT}: ツール引数で{period}文字の同じ並びが繰り返されたため、この応答を止めて再試行します。(stream was interrupted)"
                ),
            )),
        }
    }

    pub fn finish(&mut self, output_index: u64) {
        self.calls.remove(&output_index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(guard: &mut ArgumentGuard, text: &str) -> Result<(), ProviderError> {
        let chars: Vec<char> = text.chars().collect();
        for chunk in chars.chunks(512) {
            guard.observe(0, &chunk.iter().collect::<String>())?;
        }
        Ok(())
    }

    #[test]
    fn whitespace_padding_outside_strings_is_a_runaway() {
        let error = feed(
            &mut ArgumentGuard::default(),
            &format!("{{{}", " \n".repeat(5000)),
        )
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::ArgumentRunaway);
    }

    #[test]
    fn whitespace_inside_a_string_and_a_one_character_run_are_allowed() {
        let text = format!("{{\"code\":\"{}\"}}", " ".repeat(50_000));
        assert!(feed(&mut ArgumentGuard::default(), &text).is_ok());
    }

    #[test]
    fn a_short_unit_repeated_is_a_retryable_loop_even_with_slips() {
        let mut text = "}]} ".repeat(12_000);
        text.replace_range(100..101, "x");
        let error = feed(&mut ArgumentGuard::default(), &format!("{{\"a\":{text}")).unwrap_err();
        assert!(error.message.starts_with(ARGUMENT_REPEAT));
        assert!(error.kind.is_retryable());
    }

    #[test]
    fn ordinary_long_arguments_pass() {
        let text: String = (0..6000)
            .map(|i| format!("line {i} = {}; ", i * 7919 % 10007))
            .collect();
        assert!(
            feed(
                &mut ArgumentGuard::default(),
                &format!("{{\"content\":\"{text}\"}}")
            )
            .is_ok()
        );
    }
}
