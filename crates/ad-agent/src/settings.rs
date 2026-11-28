use std::time::Duration;

use crate::compaction::CompactionPolicy;
use crate::repetition::RepetitionPolicy;
use crate::retry::RetryPolicy;

/// 1 回の応答にある複数のツール呼び出しの実行順。結果はどれでも呼び出し順に並ぶ。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolExecution {
    /// 何も変えないツールは並列、`mutates()` のツールは前後と重ねずに 1 つずつ
    /// 実行する。同じファイルへの編集などが競合しないようにする (旧版も並列に
    /// 安全と宣言したツールだけを並列にしていた)。
    #[default]
    ParallelReadOnly,
    Parallel,
    Sequential,
}

/// 待っている指示を一度にいくつ渡すか。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueMode {
    All,
    OneAtATime,
}

#[derive(Clone, Debug)]
pub struct AgentSettings {
    pub compaction: CompactionPolicy,
    pub retry: RetryPolicy,
    pub repetition: RepetitionPolicy,
    /// ストリーム中のツール引数の暴走を止める。
    pub argument_guard: bool,
    /// この時間まったくイベントが届かない要求を打ち切って送り直す。600 秒は
    /// 旧版でログの無通信時間を測って決めた値。
    pub stream_idle_timeout: Option<Duration>,
    /// 中断したあと、プロバイダーの終端イベント (使用量が入る) を待つ時間。
    pub stream_abort_grace: Duration,
    /// 中断したあと、ツールが自分で終わるのを待つ時間。過ぎたら打ち切る。
    pub tool_abort_grace: Duration,
    pub tool_execution: ToolExecution,
    pub steering_mode: QueueMode,
    pub follow_up_mode: QueueMode,
}

impl Default for AgentSettings {
    fn default() -> Self {
        AgentSettings {
            compaction: CompactionPolicy::default(),
            retry: RetryPolicy::default(),
            repetition: RepetitionPolicy::default(),
            argument_guard: true,
            stream_idle_timeout: Some(Duration::from_secs(600)),
            stream_abort_grace: Duration::from_millis(500),
            tool_abort_grace: Duration::from_secs(2),
            tool_execution: ToolExecution::default(),
            steering_mode: QueueMode::All,
            follow_up_mode: QueueMode::OneAtATime,
        }
    }
}
