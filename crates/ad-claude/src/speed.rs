//! How fast the text of the running answer arrives (the old output-speed.js, as
//! claude-runner.js used it): the rate of what was received, not the model's decoding speed.
//! ad-server's tasks/speed.rs follows the same rules for ordinary tasks; it also uses the
//! service's token count, which a `claude -p` turn never did.

use std::time::{Duration, Instant};

use serde::Serialize;

/// How often a streaming rate is worked out again.
pub(crate) const INTERVAL: Duration = Duration::from_millis(300);
const MIN_SPAN: Duration = Duration::from_secs(1);
/// So few tokens after a long silence would read as far slower than the model is.
const MIN_VISIBLE_TOKENS: f64 = 25.0;

/// `OutputSpeed` in web/src/types.ts.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Speed {
    pub tokens_per_second: f64,
    /// `streaming`, or `done` once the turn is over.
    pub state: &'static str,
    pub estimated: bool,
}

/// A rough count: a quarter of a token for each ASCII character, one for any other.
fn estimate_tokens(text: &str) -> f64 {
    text.chars()
        .map(|c| if c.is_ascii() { 0.25 } else { 1.0 })
        .sum()
}

/// Measures only the latest response of one turn. The time is given, so it can be tested.
#[derive(Debug, Default)]
pub(crate) struct SpeedMeter {
    streaming: bool,
    first_at: Option<Instant>,
    last_at: Option<Instant>,
    tokens: f64,
    /// When the shown rate is worked out next.
    tick_at: Option<Instant>,
    /// The rate of the response that ended last, for the end of the turn.
    last_rate: Option<f64>,
    shown: Option<Speed>,
}

impl SpeedMeter {
    /// What to show now: nothing while a tool runs, so that an older response is not shown.
    pub fn shown(&self) -> Option<&Speed> {
        self.shown.as_ref()
    }

    /// When [`SpeedMeter::tick`] has something to do.
    pub fn tick_at(&self) -> Option<Instant> {
        self.tick_at
    }

    /// A new response: nothing of the one before is shown or kept.
    pub fn start(&mut self) {
        *self = SpeedMeter {
            streaming: true,
            ..SpeedMeter::default()
        };
    }

    /// Received text or thinking.
    pub fn push(&mut self, now: Instant, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.streaming {
            self.start();
        }
        match self.first_at {
            // The first batch has no observable generation time, so it is not counted.
            None => self.first_at = Some(now),
            Some(_) => self.tokens += estimate_tokens(text),
        }
        self.last_at = Some(now);
        self.tick_at.get_or_insert(now + INTERVAL);
    }

    /// From the first receipt to `until`, when enough arrived over long enough.
    fn rate(&self, until: Instant) -> Option<f64> {
        let (first, last) = (self.first_at?, self.last_at?);
        (last.duration_since(first) >= MIN_SPAN && self.tokens >= MIN_VISIBLE_TOKENS)
            .then(|| self.tokens / until.duration_since(first).as_secs_f64())
    }

    /// Silence within a response counts: a slow answer cannot be told from a slow network.
    pub fn tick(&mut self, now: Instant) {
        if self.tick_at.is_none_or(|at| at > now) {
            return;
        }
        self.tick_at = Some(now + INTERVAL);
        let rate = self.rate(now);
        self.publish(rate, "streaming");
    }

    /// The response ended. With `discard` its rate is not kept (tool arguments).
    pub fn pause(&mut self, discard: bool) {
        if self.streaming {
            self.last_rate = self.last_at.and_then(|last| self.rate(last));
        }
        if discard {
            self.last_rate = None;
        }
        self.streaming = false;
        self.tick_at = None;
        self.shown = None;
    }

    /// The turn ended: the last response's rate, kept with the turn.
    pub fn finish(&mut self) -> Option<Speed> {
        self.pause(false);
        self.publish(self.last_rate, "done");
        self.shown.clone()
    }

    fn publish(&mut self, rate: Option<f64>, state: &'static str) {
        self.shown = rate
            .filter(|rate| rate.is_finite() && *rate > 0.0)
            .map(|rate| Speed {
                tokens_per_second: ((rate * 10.0).round() / 10.0).max(0.1),
                state,
                estimated: true,
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(from: Instant, millis: u64) -> Instant {
        from + Duration::from_millis(millis)
    }

    fn rate(meter: &SpeedMeter) -> Option<f64> {
        meter.shown().map(|speed| speed.tokens_per_second)
    }

    #[test]
    fn a_rate_needs_a_second_and_enough_tokens_and_skips_the_first_batch() {
        assert_eq!(estimate_tokens("abcd日本"), 3.0);
        let t = Instant::now();
        let mut meter = SpeedMeter::default();
        meter.start();
        assert_eq!(meter.tick_at(), None, "nothing received yet");
        meter.push(t, &"x".repeat(4000));
        assert_eq!(meter.tick_at(), Some(at(t, 300)));
        meter.push(at(t, 900), &"日".repeat(30));
        meter.tick(at(t, 900));
        assert_eq!(rate(&meter), None, "less than a second");
        meter.push(at(t, 1000), "日");
        meter.tick(at(t, 2000));
        assert_eq!(rate(&meter), Some(15.5));
        assert_eq!(meter.tick_at(), Some(at(t, 2300)));
    }

    #[test]
    fn the_turn_keeps_the_last_responses_rate_unless_it_was_a_tool_call() {
        let t = Instant::now();
        let mut meter = SpeedMeter::default();
        meter.start();
        meter.push(t, "a");
        meter.push(at(t, 2000), &"x".repeat(400));
        meter.pause(false);
        assert_eq!((rate(&meter), meter.tick_at()), (None, None));
        let done = meter.finish().unwrap();
        assert_eq!(
            serde_json::to_value(&done).unwrap(),
            serde_json::json!({ "tokensPerSecond": 50.0, "state": "done", "estimated": true })
        );

        meter.start();
        meter.push(at(t, 3000), "a");
        meter.push(at(t, 5000), &"x".repeat(400));
        meter.pause(true);
        assert_eq!(meter.finish(), None);
    }
}
