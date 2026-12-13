//! ループの差し込み口。権限確認、結果の加工、文脈の変更、goal の継続など、
//! アプリ側の判断はここに実装する。どれも既定では何もしない。

use std::path::Path;

use ad_core::{
    AssistantMessage, CancellationToken, Message, PermissionMode, ToolOutput, ToolResultMessage,
    Usage, UserMessage,
};
use async_trait::async_trait;
use serde_json::Value;

use crate::retry::{ErrorKind, classify_error};

/// 実行しようとしているツール呼び出し。
#[derive(Debug)]
pub struct ToolCallInfo<'a> {
    pub call_id: &'a str,
    pub name: &'a str,
    /// `before_tool_call` ではモデルが出した引数、`after_tool_call` では実行した引数。
    pub arguments: &'a Value,
    /// ファイルを変えたりコマンドを実行したりするツールか。
    pub mutates: bool,
    pub mode: PermissionMode,
    pub cwd: &'a Path,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ToolDecision {
    Allow,
    /// 引数を差し替えて実行する。履歴にはモデルが出した引数が残る。
    Rewrite(Value),
    /// 実行せず、`reason` をエラー結果としてモデルに返す。
    Deny {
        reason: String,
    },
}

/// `transform_context` に渡すメッセージの使い道。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextPurpose {
    /// 次の応答の要求。
    Turn,
    /// 要約の要求 (要約する範囲だけが渡る)。
    Compaction,
}

/// 終わった 1 ターン (応答とツールの結果)。
#[derive(Clone, Debug)]
pub struct TurnInfo {
    /// この実行の中で何ターン目か (1 始まり)。
    pub turn: u32,
    pub message: AssistantMessage,
    pub tool_results: Vec<ToolResultMessage>,
    /// この実行のここまでの使用量 (再試行と要約を含む)。
    pub usage: Usage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnDecision {
    Proceed,
    /// 待っている指示があっても、ここで実行を終える。
    Stop,
}

/// 実行が終わろうとしている時点の情報。
#[derive(Clone, Debug)]
pub struct EndInfo {
    pub turns: u32,
    /// この実行で `on_agent_end` が続行させた回数。
    pub continuations: u32,
    pub last_message: AssistantMessage,
    pub usage: Usage,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EndDecision {
    Finish,
    /// これらのメッセージを足してもう一周する。空なら終了と同じ。
    Continue(Vec<UserMessage>),
}

/// モデルの履歴と、タスクごとのツール結果の保存をつなぐ。画面への通知は原文のまま。
#[async_trait]
pub trait ToolHistory: Send + Sync {
    /// 保存に成功したときだけ参照を付ける。保存できなければ結果をそのまま残す。
    async fn record(
        &self,
        result: &mut ToolResultMessage,
        arguments: &Value,
        details: Option<Value>,
    );

    /// 再取得可能なものだけ、ID と本文の代わりに渡す短い案内を返す。
    async fn markers(&self, ids: Vec<String>) -> std::collections::HashMap<String, String>;
}

/// `cancel` は利用者の中断。ループ側も中断を待つので、守らないフックでも
/// 実行は止まる。そのとき未完了の future は破棄される。
#[async_trait]
pub trait Hooks: Send + Sync + 'static {
    fn tool_history(&self) -> Option<&dyn ToolHistory> {
        None
    }

    /// ツールを実行する前の権限確認。呼び出しの順に 1 件ずつ呼ぶ。
    async fn before_tool_call(
        &self,
        _call: &ToolCallInfo<'_>,
        _cancel: &CancellationToken,
    ) -> ToolDecision {
        ToolDecision::Allow
    }

    /// 実行した結果を、履歴に入れる前に加工する。中断後に猶予内で終わらないと、
    /// 加工前の内容は残さず中断の結果に置き換える。
    async fn after_tool_call(
        &self,
        _call: &ToolCallInfo<'_>,
        output: ToolOutput,
        _cancel: &CancellationToken,
    ) -> ToolOutput {
        output
    }

    /// 要求ごとにシステムプロンプトのコピーを更新する。要約やトークン見積もりにも使う。
    fn refresh_system_prompt(&self, _prompt: &mut String) {}

    /// モデルに送る直前のメッセージを変える。履歴は変わらない。エラーを返すと
    /// 実行は失敗で終わる。
    async fn transform_context(
        &self,
        messages: Vec<Message>,
        _purpose: ContextPurpose,
        _cancel: &CancellationToken,
    ) -> anyhow::Result<Vec<Message>> {
        Ok(messages)
    }

    /// 毎ターンの後に、続けてよいかを決める (予算やツールによる完了の宣言など)。
    async fn should_continue(&self, _turn: &TurnInfo, _cancel: &CancellationToken) -> TurnDecision {
        TurnDecision::Proceed
    }

    /// ツール呼び出しも待っている指示もなく、実行が終わろうとするときに呼ぶ。
    /// goal はここで次の周を始めるか決める。回数の上限は実装側で持つ。
    ///
    /// 待機してよい。待っている間に `steer` や `follow_up` が届くと、この future
    /// は破棄して先にそれを処理し、次に終わろうとするときに呼び直す。
    /// 破棄されても状態が壊れないように実装する。
    async fn on_agent_end(&self, _end: &EndInfo, _cancel: &CancellationToken) -> EndDecision {
        EndDecision::Finish
    }

    /// 本文もツール呼び出しもない正常終了を、再送せずに受け入れるか。
    /// `last` はこの要求でモデルに渡した最後のメッセージ。
    fn allow_empty_response(&self, _last: Option<&Message>) -> bool {
        false
    }

    /// 失敗した応答の扱い。プロバイダー固有の判定がある場合に差し替える。
    fn classify_error(&self, message: &AssistantMessage) -> ErrorKind {
        classify_error(message)
    }
}

/// 何も差し込まない実装。
pub struct NoHooks;

impl Hooks for NoHooks {}
