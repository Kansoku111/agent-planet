# 計画

## ゴール
旧 Agent Desk の機能をなるべく引き継ぎ、見た目はほぼ同じまま、サーバーとエージェント基盤を Rust にする。

対象外（入れない）: TM の観測者機能、Browser Use（旧版でも Chrome DevTools だけを使っていた）、GPT のキャッシュ調査用の記録、旧データの取り込み（旧版を残せばそちらで見られる。2026-11-30 利用者が判断。一度作った設定の「取り込み」も外した）。

後回し（公開や配布を決めたときに）: Linux・macOS 対応、MCP のリソース用ツール。

後で入れる（2026-11-30 利用者が判断）: PTC。E:\ptc-zero で自作した実行エンジンを `ptc/engine/` に置き、組み込みの段取りは `docs/ptc.md`。準備は F:\Agent-Planet-wt\ptc（wave4/ptc）。

入れる（2026-11-30 利用者が判断）: GPT の hosted web_search（通常タスクでモデルが Web を調べる機能）。担当 websearch（F:\Agent-Planet-wt\websearch、wave4/websearch）。旧版で削除済みの Plan・eco・チャット＋Web 検索・高速モード・AB・チェックポイント。

[Agent Planet Browser の実装・検証結果](agent-planet-browser.md)。Brave・Chrome・Edge を Rust から CDP で直接操作する。Node.js はブラウザーのトレース分析・監査時だけ使う。

## 構成
- `web/`: 旧版の画面をコピー。サーバーとのやり取り（WebSocket JSON-RPC と HTTP）は旧版と同じ形を保ち、画面側の変更は最小にする。
- `crates/ad-core`: 共通の型・トレイト（メッセージ、Provider、Tool、CommandRunner、AgentEvent）。
- `crates/ad-agent`: エージェントループ（pi の agent-core 相当）。ストリーミング、ツール実行、途中で指示を足す（steer）、続きの指示（follow-up）、中断、再開、要約（compaction）、goal のための差し込み口。
- `crates/ad-provider-openai`: OpenAI Responses API。ChatGPT サブスクリプション（旧版の SIWC: OAuth と WebSocket）を含む。
- `crates/ad-provider-anthropic`: Anthropic Messages API。
- `crates/ad-provider-chat`: OpenAI 互換 Chat Completions（DeepSeek、ローカル LLM、OpenCode Go、Command Code など）。
- `crates/ad-sandbox`: CommandRunner の実装。Windows は Codex のサンドボックス部品で 読み取り専用 / 作業フォルダだけ書ける / 全権限 を分ける。
- `crates/ad-tools`: 組み込みツール（read / write / edit / ls / find / grep / bash）。
- `crates/ad-mcp`: MCP クライアント（stdio / HTTP）。MCP のツールを ad-core の Tool として出す。
- `crates/ad-server`: HTTP + WebSocket サーバー。`web/dist` を配信し、旧版と同じプロトコルを話す。タスク・設定・保存を受け持つ。
- 後の段階で足すクレート: Codex app-server 連携（GP）、Claude Code 連携と対話端末（CL）、チーム、プリセット、デスクトップ操作 MCP、画像生成 MCP など。

## 進め方
1. 第1波（並行）: 仕様の書き出し（`docs/spec/`）、ad-agent、3 つのプロバイダー、ad-sandbox、ad-tools、ad-mcp、ad-server の骨格＋web コピー。各担当は自分のクレートだけを書く。
2. 統合: ad-server にエージェントをつなぎ、通常タスクの「作る → 送る → 返事が流れる → 止める → 再開」を通す。
3. 第2波以降: 仕様の機能一覧に沿って、設定・権限・履歴・MCP 設定・GP・CL・チーム・goal・TM・プリセットなどを順に移す。
4. 実機での並行運用と乗り換えは利用者が行う。

## 担当範囲（第1波）
| 担当 | 書いてよい場所 |
|---|---|
| spec | `docs/spec/` |
| agent | `crates/ad-agent/` |
| openai | `crates/ad-provider-openai/` |
| anthropic | `crates/ad-provider-anthropic/` |
| chat | `crates/ad-provider-chat/` |
| sandbox | `crates/ad-sandbox/`、`THIRD_PARTY_NOTICES.md` |
| tools | `crates/ad-tools/` |
| mcp | `crates/ad-mcp/` |
| server | `crates/ad-server/`、`web/`、`package.json`、`package-lock.json`、`scripts/` |
| 統合担当（リーダー） | ルート `Cargo.toml`、`Cargo.lock`、`crates/ad-core/`、`AGENTS.md`、`docs/plan.md` |

## 担当範囲（第3波、2026-11-29）
第1波と統合（通常タスクが一周）は完了。第3波は git worktree で分ける。
| 担当 | 作業場所（ブランチ） | 書いてよい場所 |
|---|---|---|
| server | F:\Agent-Planet（main） | 段 2・3 と goal。crates/ad-server、crates/ad-agent、web/、scripts/ |
| gp | F:\Agent-Planet-wt\gp（wave3/gp） | 段 4a。新クレート crates/ad-codex、ad-server の GP 用モジュールと登録、web の GP 画面、package.json（@openai/codex の追加） |
| cl | F:\Agent-Planet-wt\cl（wave3/cl） | 段 4b。新クレート crates/ad-claude、ad-server の CL 用モジュールと登録、web の CL 画面 |
| mcpsrv | F:\Agent-Planet-wt\mcpsrv（wave3/mcpsrv） | Agent Planet が外部エージェントに出す MCP の土台と、組み込み MCP（デスクトップ操作・会話履歴の検索・ブラウザー操作の起動）。新クレート crates/ad-builtin-mcp、ad-server の登録 |
worktree の担当は、終える前に main を取り込み（git merge main）、衝突を解いてテストを通してから報告する。main への取り込みはリーダーが行う。ad-core とルート Cargo.toml の変更は報告で依頼する。
| ops | F:\Agent-Planet-wt\ops（wave3/ops） | 段 7: 使用量・料金の画面と記録、スマホ接続、更新と配布、Command Code などの一覧の自動更新。ad-server の該当モジュール、web の該当画面、scripts/ の配布用 |
| import | F:\Agent-Planet-wt\import（wave3/import） | 段 8: 旧データの取り込み（2026-11-30 機能ごと削除） |
（2026-11-30 追記）server は main で段 5 のうち GP・CL に依存しない部分（同じ種類のサブエージェントとパネル、サイドチャット、通常タスクの利用上限フォールバック）を担当。
（2026-11-30 追記）server は完了。チーム（TM）とプリセットは担当 team が main で行う。cl は wave3/cl でサブエージェントの橋渡し・CL と GP の上限切り替え・GP と CL のサイドチャット。ops は wave3/ops で段 7。ビルドは CARGO_INCREMENTAL=0（F: が一度満杯になった）。
