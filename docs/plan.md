# 計画

## ゴール
旧 Agent Desk の機能をなるべく引き継ぎ、見た目はほぼ同じまま、サーバーとエージェント基盤を Rust にする。

対象外（入れない）: PTC（別の場所で自作中）、TM の観測者機能。旧版で削除済みの Plan・eco・チャット＋Web 検索・高速モード・AB・チェックポイント。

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
4. 旧データの取り込み。
5. 実機での並行運用と乗り換えは利用者が行う。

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
