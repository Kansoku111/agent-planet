//! Prefer the engine's decode speed. Otherwise estimate arrival speed from text
//! while streaming and from billed output, when available, at completion.

use std::time::{Duration, Instant};

use serde::Serialize;

/// How often a streaming rate is worked out again.
pub const INTERVAL: Duration = Duration::from_millis(300);
const MIN_SPAN: Duration = Duration::from_secs(1);
/// GPT sends a short heading after a long hidden thought. So few tokens over that silence
/// would read as 0.1 t/s while the model is generating far faster.
const MIN_VISIBLE_TOKENS: f64 = 25.0;

/// `OutputSpeed` in web/src/types.ts.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Speed {
    pub tokens_per_second: f64,
    /// `streaming`, or `done` once the turn is over.
    pub state: &'static str,
    pub estimated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub basis: Option<&'static str>,
}

/// A rough count: a quarter of a token for each ASCII character, one for any other.
pub fn estimate_tokens(text: &str) -> f64 {
    text.chars()
        .map(|c| if c.is_ascii() { 0.25 } else { 1.0 })
        .sum()
}

fn per_second(tokens: f64, span: Duration) -> f64 {
    tokens / span.as_secs_f64()
}

/// Measures only the latest response of one turn.
#[derive(Default)]
pub struct SpeedMeter {
    streaming: bool,
    /// The block being received, to see when the next one starts.
    block: Option<usize>,
    response_at: Option<Instant>,
    first_at: Option<Instant>,
    last_at: Option<Instant>,
    tokens: f64,
    /// From the billed output, which includes hidden thinking and tool arguments.
    billed: Option<f64>,
    measured: Option<f64>,
    last: Option<(f64, Option<&'static str>)>,
    shown: Option<Speed>,
}

impl SpeedMeter {
    /// What to show now. `None` while a tool runs, so that an older response is not shown.
    pub fn shown(&self) -> Option<&Speed> {
        self.shown.as_ref()
    }

    pub fn streaming(&self) -> bool {
        self.streaming
    }

    /// A new response: nothing of the one before is shown.
    pub fn start(&mut self) {
        *self = SpeedMeter {
            streaming: true,
            ..SpeedMeter::default()
        };
    }

    /// Received text or thinking of block `index`.
    pub fn push(&mut self, now: Instant, index: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.streaming {
            self.start();
        }
        // Hidden thinking happens between blocks, so the live window starts again at each.
        if self.block.is_some_and(|block| block != index) {
            self.first_at = None;
            self.last_at = None;
            self.tokens = 0.0;
            if self.measured.is_none() {
                self.publish(None, "streaming", None);
            }
        }
        self.block = Some(index);
        self.response_at.get_or_insert(now);
        match self.first_at {
            // The first batch has no observable generation time, so it is not counted.
            None => self.first_at = Some(now),
            Some(_) => self.tokens += estimate_tokens(text),
        }
        self.last_at = Some(now);
    }

    /// Spans reasoning and text. Publish at the normal tick, not on every token.
    pub fn measured(&mut self, rate: f64) {
        if self.streaming && rate > 0.0 && (rate * 10.0).is_finite() {
            self.measured = Some(rate);
        }
    }

    /// The service's count of the response's output.
    pub fn usage(&mut self, now: Instant, output_tokens: u64) {
        if let Some(from) = self.response_at.filter(|_| self.streaming)
            && output_tokens > 0
            && now.duration_since(from) >= MIN_SPAN
        {
            self.billed = Some(per_second(output_tokens as f64, now.duration_since(from)));
        }
    }

    /// From the first receipt to `until`, when enough arrived over long enough.
    fn rate(&self, until: Instant) -> Option<f64> {
        let (first, last) = (self.first_at?, self.last_at?);
        (last.duration_since(first) >= MIN_SPAN && self.tokens >= MIN_VISIBLE_TOKENS)
            .then(|| per_second(self.tokens, until.duration_since(first)))
    }

    /// Silence within a response counts: a slow answer cannot be told from a slow network.
    pub fn tick(&mut self, now: Instant) {
        if self.streaming && self.last_at.is_some() {
            if self.measured.is_some() {
                self.publish(self.measured, "streaming", Some("server"));
            } else {
                self.publish(self.rate(now), "streaming", None);
            }
        }
    }

    /// The response ended. With `discard` its rate is not kept: tool arguments, or a
    /// response that is sent again.
    pub fn pause(&mut self, discard: bool) {
        if self.streaming {
            self.last = self
                .measured
                .map(|rate| (rate, Some("server")))
                .or_else(|| self.billed.map(|rate| (rate, Some("usage"))))
                .or_else(|| self.rate(self.last_at?).map(|rate| (rate, None)));
        }
        if discard {
            self.last = None;
        }
        self.streaming = false;
        self.publish(None, "paused", None);
    }

    /// The turn ended: the last response's rate, kept with the turn.
    pub fn finish(&mut self) -> Option<Speed> {
        self.pause(false);
        let (rate, basis) = self.last?;
        self.publish(Some(rate), "done", basis);
        self.shown.clone()
    }

    fn publish(&mut self, rate: Option<f64>, state: &'static str, basis: Option<&'static str>) {
        self.shown = rate
            .filter(|rate| rate.is_finite() && *rate > 0.0)
            .map(|rate| Speed {
                tokens_per_second: ((rate * 10.0).round() / 10.0).max(0.1),
                state,
                estimated: basis != Some("server"),
                basis,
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
        meter.push(t, 0, &"x".repeat(4000));
        meter.push(at(t, 900), 0, &"日".repeat(30));
        meter.tick(at(t, 900));
        assert_eq!(rate(&meter), None, "less than a second");
        meter.push(at(t, 1000), 0, "日");
        meter.tick(at(t, 2000));
        assert_eq!(rate(&meter), Some(15.5));
        // A new block starts a new window.
        meter.push(at(t, 5000), 1, "abc");
        assert_eq!(rate(&meter), None);
        meter.push(at(t, 6000), 1, &"x".repeat(96));
        meter.tick(at(t, 6000));
        assert_eq!(rate(&meter), None, "24 tokens");
    }

    #[test]
    fn server_rate_spans_blocks_and_supersedes_usage_but_not_a_discard() {
        let t = Instant::now();
        let mut meter = SpeedMeter::default();
        meter.push(t, 0, "thinking");
        meter.measured(73.24);
        assert_eq!(rate(&meter), None);
        meter.tick(at(t, 300));
        assert_eq!(rate(&meter), Some(73.2));
        meter.push(at(t, 400), 1, "answer");
        assert_eq!(rate(&meter), Some(73.2));
        meter.measured(80.37);
        meter.usage(at(t, 2000), 100);
        let done = meter.finish().unwrap();
        assert_eq!(
            (done.tokens_per_second, done.basis, done.estimated),
            (80.4, Some("server"), false)
        );

        meter.start();
        meter.push(t, 0, "x");
        meter.measured(0.0);
        meter.measured(f64::NAN);
        assert_eq!(meter.finish(), None);
        meter.start();
        meter.measured(40.0);
        meter.pause(true);
        meter.measured(50.0);
        assert_eq!(meter.finish(), None);
    }

    #[test]
    fn the_billed_output_wins_once_the_response_is_complete() {
        let t = Instant::now();
        let mut meter = SpeedMeter::default();
        meter.start();
        meter.push(t, 0, "a");
        meter.push(at(t, 1500), 0, &"x".repeat(400));
        meter.usage(at(t, 2000), 100);
        meter.pause(false);
        assert_eq!(meter.shown(), None);
        let done = meter.finish().unwrap();
        assert_eq!(
            (done.tokens_per_second, done.state, done.basis),
            (50.0, "done", Some("usage"))
        );
        assert_eq!(
            serde_json::to_value(&done).unwrap(),
            serde_json::json!({ "tokensPerSecond": 50.0, "state": "done", "estimated": true, "basis": "usage" })
        );

        // A tool call discards the response; nothing is left to report.
        meter.start();
        meter.push(at(t, 3000), 0, "a");
        meter.push(at(t, 5000), 0, &"x".repeat(400));
        meter.pause(true);
        assert_eq!(meter.finish(), None);
    }
}
