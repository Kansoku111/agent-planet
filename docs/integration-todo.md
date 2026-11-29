# 統合で残っていること（リーダー用メモ）

## 統合のときに直すこと
- ad-core: consider AssistantMessage.error_kind instead of string classification
- root Cargo.toml: move reqwest 0.12, regex to workspace deps
- rustfmt.toml at root (max_width=120)
- serde_json preserve_order at workspace
- shell: Git Bash を選ぶ設定はない（ad-sandbox は対応済み。旧版にも設定はなく、Windows は PowerShell）
- NOTICES: dsh (MIT) texts reused by ad-tools; distributed deps attribution (similar, encoding_rs, unicode-ident)
- ad-core optional: error kind + retry_after structured; compaction marker; retry/compaction AgentEvents
- flaky: ad-sandbox windows endless_output_does_not_starve_the_timeout failed once under heavy parallel build load
- MCP resources tools (list_mcp_resources etc) for Agent Desk own server
- NOTICES: dsh mcp-client MIT behaviour reuse
- openai gaps: hosted web_search, usage remaining display, image downscale, additional_tools, cache diagnostics

## 段 5 の残り（通常タスク側は実装済み）
- サブエージェントの橋渡し: `Tasks::bridge_subagents(SubagentBridge)` は差し込み口だけ。送り先が Codex / Claude Code の設定では、サブエージェントを出さずに理由を表示する（黙って同じ種類に落とさない）。つなぐ側は、送り先の子の使用量を親に合算する。
- サイドチャット: 通常タスクだけ。Codex・Claude Code のタスクは「まだ使えません」。
- 利用上限の切り替え: `claude:` の候補は「Claude Codeへの切り替えを利用できません」で止まる。Claude Code のタスクへの引き継ぎ（旧版 normal-fallback-handoff.js の handoffThreadToClaude、会話は抜粋）は未実装。
- docs/spec/protocol.md §5.7: `sideChat.*` の対象は `taskId`。旧版の `{kind, id}` は `id` が要求番号に上書きされる（旧版の画面からは動かなかったとみられる）。
- skills.translate の haiku は、確認済みの認証方式が必要（旧版と同じ）。新版で確認を保存できるのは、設定 → モデル → 利用上限時の切り替え（`claude:` の候補を選んだとき、`fallback.confirmClaude`）だけで、エラー文の「チームの設定」は未移植。翻訳の確認ダイアログに認証の確認を足すかは未決定。
- ad-sandbox の Unix 側（unix.rs に足した何もしない関数）は、Windows でしか開発していないので未コンパイル。
