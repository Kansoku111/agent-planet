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
- サブエージェントの橋渡し（`ad-server` の `bridge/` に実装済み）: 別の種類の子の使用量は、旧版と同じく子のカードにだけ出し、親のターンには足さない。親にも足すかは未決定。通常タスクの子の要求は、旧版（dsh のログを集計）と同じく使用量の履歴に数える。
- 利用上限の切り替え: GP タスクの自動切り替えと `codex:` の切り替え先は、旧版にもないので作っていない。
- docs/spec/protocol.md §5.7: `sideChat.*` の対象は `taskId`。旧版の `{kind, id}` は `id` が要求番号に上書きされる（旧版の画面からは動かなかったとみられる）。
- skills.translate の haiku は、確認済みの認証方式が必要（旧版と同じ）。確認を保存できる画面は、チームの開始と設定（`team.create` / `team.update` の `authConfirmation`）、設定 → モデル → 利用上限時の切り替え（`claude:` の候補を選んだとき）、CL タスクのサイドチャット欄（後の 2 つは `fallback.confirmClaude`）。エラー文は旧版のまま「チームの設定」を案内する。翻訳の確認ダイアログに認証の確認を足すかは未決定。
- ad-sandbox の Unix 側（unix.rs に足した何もしない関数）は、Windows でしか開発していないので未コンパイル。

## 段 7 の残り（運用。使い方と旧版との違いは docs/operations.md）
- 旧版の使用量の履歴: ad-import は `usage-history.json` を対象外にしていて、説明の「使用量の画面は別に作成中です」も古い。受け口は `app.ops.usage.import_old(label, &Value)`。
- Claude の利用上限: 画面なし実行（橋渡し、CL のサイドチャット、チームの Claude の子）の `RunnerEvent::RateLimits` は `app.ops.usage.claude_limits_reading()` に渡している。
- 使用量: 数えるのは通常タスクと、橋渡しで動く通常タスクの子。旧版は TM の dsh 担当の分も数えたので、チームの実行を通常タスクの記録を通さずに足す場合は `app.ops.usage.record()` を呼ぶ。
- 配布 zip: Rust の依存クレートの帰属表示（上の NOTICES の項目。qrcode と if-addrs を足した）。更新の取得元は、公開先が決まったら既定値を決める。
- 窓の AppUserModelID が旧版と同じ（プロファイルのフォルダ名が同じ）。分けるなら `AppPaths.browser_profile` の名前と scripts/install-shortcut.ps1 の値を一緒に変える。

## 計画から外したもの・後回し（2026-11-30、利用者が判断。docs/plan.md）
- 外した: Browser Use、GPT のキャッシュ調査、旧版の GP・CL・チームのタスクと使用量の履歴の取り込み。上の項目のうちこれに当たるものは対応しない。
- 後回し: Linux・macOS（ad-sandbox の Unix 側の未コンパイルを含む）、MCP のリソース用ツール、配布用の依存の帰属表示。
