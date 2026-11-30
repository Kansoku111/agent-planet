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
- skills.translate の haiku は、確認済みの認証方式が必要（旧版と同じ）。翻訳の確認ダイアログに認証の確認欄を足した（`skills.claudeAuth` で翻訳を動かすフォルダーの認証を表示し、利用者が同意したときだけ `skills.translate` の `authConfirmation` で保存する）。
- ad-sandbox の Unix 側（unix.rs に足した何もしない関数）は、Windows でしか開発していないので未コンパイル。

## 段 6（チーム・プリセット）の残り
- Codex のリーダーは変更できず、利用上限でも切り替えない（旧版も同じ）。`codex:` を切り替え先にもできない。通常タスクのリーダーと Claude Code の端末のリーダーは、互いに変更・切り替えできる（Claude Code へは、利用者が認証と課金の確認に同意したときだけ）。
- プリセット: 旧版の、検証中の一時的な変更を見張るファイル監視は移していない（検証の前後のフォルダーの指紋を比べるだけ）。
- 旧版との違い（理由: リーダーの指示を受けて、自動の拒否と取り消しをやめた）: Codex の子の承認と質問は、旧版では拒否・取り消しだったが、リーダーに届け、`approve` で答える（質問は `answers`）。秘密の値の質問はリーダーに答えさせず、利用者に知らせて子の画面で答えてもらう。子はフルアクセス（承認方針 never）なので、実際に届くのは主に質問。
- Codex の子とリーダーに利用者のカスタム指示（Codex 向け）を渡すかは、チームの「パーソナライズ」に従う（旧版と同じ。`RunnerOptions::instructions` がタスクごとに決める）。
- 画面の確認は `node scripts/e2e-team.mjs`（偽のモデル。委託→検証→差分→親へ返す、チーム開始→子の報告）。`npm run e2e:team` でも動く。

## 段 7 の残り（運用。使い方と旧版との違いは docs/operations.md）
- 旧版の使用量の履歴: ad-import は `usage-history.json` を対象外にしていて、説明の「使用量の画面は別に作成中です」も古い。受け口は `app.ops.usage.import_old(label, &Value)`。
- Claude の利用上限: 画面なし実行（橋渡し、CL のサイドチャット、チームの Claude の子）の `RunnerEvent::RateLimits` は `app.ops.usage.claude_limits_reading()` に渡している。
- 使用量: 数えるのは通常タスクと、橋渡しで動く通常タスクの子。通常タスクとして動くチームの子とプリセットの担当も、タスクとして数える。Claude・Codex の子と担当は、旧版の GP・CL と同じく数えない。
- 配布 zip: Rust の依存クレートの帰属表示（上の NOTICES の項目。qrcode と if-addrs を足した）。更新の取得元は、公開先が決まったら既定値を決める。

## 計画から外したもの・後回し（2026-11-30、利用者が判断。docs/plan.md）
- 外した: Browser Use、GPT のキャッシュ調査、旧版の GP・CL・チームのタスクと使用量の履歴の取り込み。上の項目のうちこれに当たるものは対応しない。
- 後回し: Linux・macOS（ad-sandbox の Unix 側の未コンパイルを含む）、MCP のリソース用ツール、配布用の依存の帰属表示。
