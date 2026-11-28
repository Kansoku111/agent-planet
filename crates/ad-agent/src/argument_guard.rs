//! ストリーム中のツール引数の暴走を止める。旧 Agent Desk の
//! `server/siwc-stream-guard.js` の移植。
//!
//! 観測された暴走は 2 種類ある。JSON の外側に空白を出し続けるものと、短い並びを
//! 何十万文字も繰り返すもの。どちらもデータは届き続けるので無通信タイムアウト
//! では止まらず、バックエンドが切るまで 3〜37 分かかった。引数は切り詰めず、
//! 途中の呼び出しは実行しない。
//!
//! 繰り返しの窓は 32,768 文字。表や固定データのような正当な繰り返しを通せて、
//! 観測した暴走 (10 万文字超) は止まる長さ。旧版で記録済みの 152,778 呼び出し
//! を流し直したとき、検出されたのは本物の暴走だけだった。

use std::collections::{HashMap, VecDeque};

pub const ARGUMENT_RUNAWAY_ERROR: &str = "AGENT_TOOL_ARGUMENT_RUNAWAY";
pub const ARGUMENT_REPEAT_ERROR: &str = "AGENT_TOOL_ARGUMENT_REPEAT";

const WHITESPACE_LIMIT: usize = 8192;
const REPEAT_WINDOW: usize = 32768;
const MAX_PERIOD: usize = 64;
const CHECK_EVERY: usize = 4096;
/// 繰り返しは完全一致とは限らない (観測例では 76,000 文字中に 2 か所崩れた)。
/// 崩れた 1 文字が壊す比較は高々 2 つなので、1 単位ずらした自分と 32 か所
/// (窓の 0.1%) まで違っても同じ単位の繰り返しとみなす。
const SLIPS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Runaway {
    /// 文字列の外の空白が続いた。送り直さない。
    Whitespace,
    /// 短い並びの繰り返し。この応答を止めて送り直す。
    Repetition { period: usize },
}

impl Runaway {
    pub fn error_text(self) -> String {
        match self {
            Runaway::Whitespace => format!(
                "{ARGUMENT_RUNAWAY_ERROR}: ツール引数で空白のみの出力が続いたため停止しました。自動再送は行いません。"
            ),
            Runaway::Repetition { period } => format!(
                "{ARGUMENT_REPEAT_ERROR}: ツール引数で{period}文字の同じ並びが繰り返されたため、この応答を止めて再試行します。"
            ),
        }
    }
}

#[derive(Default)]
struct CallState {
    quoted: bool,
    escaped: bool,
    padding: usize,
    tail: VecDeque<char>,
    since_check: usize,
}

#[derive(Default)]
pub(crate) struct ArgumentGuard {
    calls: HashMap<usize, CallState>,
}

impl ArgumentGuard {
    pub fn observe(&mut self, index: usize, delta: &str) -> Option<Runaway> {
        let state = self.calls.entry(index).or_default();
        for ch in delta.chars() {
            if state.quoted {
                if state.escaped {
                    state.escaped = false;
                } else if ch == '\\' {
                    state.escaped = true;
                } else if ch == '"' {
                    state.quoted = false;
                }
                state.padding = 0;
            } else if ch == '"' {
                state.quoted = true;
                state.padding = 0;
            } else if matches!(ch, ' ' | '\t' | '\n' | '\r') {
                state.padding += 1;
                if state.padding > WHITESPACE_LIMIT {
                    return Some(Runaway::Whitespace);
                }
            } else {
                state.padding = 0;
            }
            if state.tail.len() == REPEAT_WINDOW {
                state.tail.pop_front();
            }
            state.tail.push_back(ch);
            state.since_check += 1;
        }
        if state.tail.len() < REPEAT_WINDOW || state.since_check < CHECK_EVERY {
            return None;
        }
        state.since_check = 0;
        repeating_period(state.tail.make_contiguous()).map(|period| Runaway::Repetition { period })
    }

    pub fn finish(&mut self, index: usize) {
        self.calls.remove(&index);
    }
}

fn mismatches(tail: &[char], period: usize) -> usize {
    tail.iter()
        .skip(period)
        .zip(tail.iter())
        .filter(|(a, b)| a != b)
        .take(SLIPS + 1)
        .count()
}

/// `tail` が短い単位の繰り返しなら、その長さ。1 文字の連続は対象外
/// (区切り線などで正当に現れる)。
fn repeating_period(tail: &[char]) -> Option<usize> {
    if mismatches(tail, 1) <= SLIPS {
        return None;
    }
    (2..=MAX_PERIOD).find(|&period| mismatches(tail, period) <= SLIPS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(text: &str) -> Option<Runaway> {
        let mut guard = ArgumentGuard::default();
        let chars: Vec<char> = text.chars().collect();
        for chunk in chars.chunks(7) {
            if let Some(found) = guard.observe(0, &chunk.iter().collect::<String>()) {
                return Some(found);
            }
        }
        None
    }

    #[test]
    fn stops_padding_outside_strings_only() {
        let padded = format!("{{\"a\":1,{}", " ".repeat(WHITESPACE_LIMIT + 1));
        assert_eq!(feed(&padded), Some(Runaway::Whitespace));
        let inside = format!("{{\"a\":\"{}\"}}", " ".repeat(WHITESPACE_LIMIT * 2));
        assert_eq!(feed(&inside), None);
    }

    #[test]
    fn stops_a_short_repeated_unit() {
        let looped = format!("{{\"old_string\":{}", "}]} (sic) ".repeat(5000));
        assert!(matches!(
            feed(&looped),
            Some(Runaway::Repetition { period: 10 })
        ));
        let blank_lines = format!("{{\"content\":\"{}", "\\n".repeat(30_000));
        assert!(matches!(
            feed(&blank_lines),
            Some(Runaway::Repetition { period: 2 })
        ));
    }

    #[test]
    fn tolerates_rare_slips_in_a_loop() {
        let mut looped = "\\u001b[0m".repeat(5000);
        looped.replace_range(900..909, "\\u001b[0b");
        assert!(matches!(feed(&looped), Some(Runaway::Repetition { .. })));
    }

    #[test]
    fn allows_separators_and_varied_content() {
        let separator = format!("{{\"content\":\"{}\"}}", "=".repeat(60_000));
        assert_eq!(feed(&separator), None);
        let table: String = (0..4000)
            .map(|i| format!("row {i}, value {}\\n", i * 7))
            .collect();
        assert_eq!(feed(&format!("{{\"content\":\"{table}\"}}")), None);
        // 窓に満たない繰り返しは止めない。
        assert_eq!(feed(&"ab".repeat(10_000)), None);
    }
}
