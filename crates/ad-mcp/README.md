# ad-mcp

MCP クライアント。stdio（子プロセス）と Streamable HTTP（応答は JSON でも SSE でもよい）のサーバーに接続し、ツールを `ad_core::Tool` として出す。

```rust
let configs = ad_mcp::parse_mcp_servers(&json)?;        // {"mcpServers": {...}} 形式
let manager = McpManager::start(configs, &cancel).await?;
let tools = manager.tools();                            // Vec<Arc<dyn Tool>>
let extra_prompt = manager.instructions();              // サーバーの instructions
manager.shutdown().await;
```

| API | 用途 |
|---|---|
| `McpManager::start` | 全サーバーを起動する。1つでも失敗したら残りも止めてエラーを返す |
| `McpServer::start` + `McpManager::from_servers` | 失敗したサーバーを除いて続けたい場合 |
| `McpServer::subscribe` | 状態（接続中・再接続中・断念・停止）とツール一覧の変化を受け取る。変化したら `tools()` を取り直す |
| `McpServer::reconnect` / `shutdown` | 手動の再接続、停止（プロセスが消えるまで待つ） |

## SDK

公式の Rust SDK [rmcp](https://github.com/modelcontextprotocol/rust-sdk) 3.12（Apache-2.0、一部 MIT）を使う。採用理由は、公式で更新が続いていること、Streamable HTTP（SSE、セッション、期限切れ時の再初期化）を持っていること。使うのは通信と型だけで、子プロセス、期限、再接続、結果の変換は旧版に合わせて自作した。代替案は JSON-RPC の自作だが、HTTP 側の仕様追従を抱えることになるので見送った。

## 旧版（dsh の mcp-client）に合わせた挙動

- ツール名は `mcp__<server>__<tool>`。使えない文字があるか 64 文字を超える名前は、置換して 12 桁のハッシュを付ける。サーバー名の正規化も同じ（旧版の関数が出した値をテストで固定している）。
- 呼び出しの期限は 60 秒。サーバー設定の `env` の `AGENT_DESK_TOOL_TIMEOUT_MS` か `tool_timeout_sec` で変えられる。期限切れと中断ではサーバーに `notifications/cancelled` を送る。呼び出しは再試行しない。
- 最初の起動に失敗したら再試行しない。接続後に切れたら 0.5 秒から倍にして最大 30 秒間隔で 10 回まで再接続する。30 秒以上つながっていた場合だけ回数を戻す。再接続中はツールを残し、断念したら外す。
- 結果の画像は PNG・JPEG・WebP・GIF だけを `ContentBlock::Image` にする（20 枚、各 50 MiB まで）。1枚でも不正なら、その結果の画像はすべて説明文にする。`isError` の結果は文字だけにする。
- 子プロセスには、親の環境変数のうち名前に `KEY`・`PASSWORD`・`SECRET`・`TOKEN` を含むものと `DSH_*` を渡さない。必要なものはサーバー設定の `env` に書く。
- サーバーの instructions は `### MCP server: <name>` の見出しを付ける。32 KiB を超えたら接続失敗にする。
- すべて組み込みサーバー（`chrome`・`desktop`・`history`・`imagegen`）なら並列に、それ以外を含むなら順番に起動する。

## 旧版との違い

- 起動全体（起動・初期化・一覧取得）に 60 秒の期限がある。
- まず通常の `initialize` を送り、JSON-RPC エラーで断られたときだけ 2026-07-28 版の `server/discover` を試す（旧版は discover を先に送る）。今あるサーバーに知らない要求を送らないため。
- Windows のコマンド解決は `PATH` と `PATHEXT` だけを見て、作業フォルダは探さない。ワークスペースに置かれた `npx.cmd` などを実行しないため。
- 終了は、標準入力を閉じて 2 秒待ち、残ったプロセスツリーをまとめて止める（Windows は Job Object なので、Agent Planet が落ちても残らない）。
- 本体が終了したのに標準出力が閉じない場合は、5 秒後に切断とみなす。
- 同じツールを2回返すサーバーは、2回目を無視する（旧版は一覧全体をエラーにする）。サーバーをまたいで名前が重なる場合は、後の方にハッシュを付ける。
- 画像データは中身の先頭バイトと宣言した形式が合うかも確かめる。合わない画像が履歴に入ると、以後のモデルへの要求がすべて失敗するため。

## 扱わないもの

- 旧版の HTTP+SSE（2024-11-05 の2エンドポイント方式）。旧版も未対応。
- MCP のリソース（旧版の dsh にあった `list_mcp_resources` などのツール）、prompts、sampling、elicitation、OAuth。
- ツール実行の権限判定。MCP サーバーはサンドボックスの外で動くので、`ToolContext::mode` は呼び出しに影響しない。許可するかは `execute` の前に決める。`Tool::mutates` は、サーバーが `readOnlyHint` を付けたツールだけ false。
- 画像の縮小と、画像を扱えないモデルへの対応（呼び出し側の仕事）。

## テスト

`cargo test -p ad-mcp`。`PATH` に Node.js が必要。テスト用サーバーは `tests/fixtures/mcp-test-server.mjs`（依存なし。わざと落ちる・固まる動きも持つ）で、127.0.0.1 だけを使う。
Windows では公式の `@modelcontextprotocol/server-everything` 2.4.0 との接続（`node`、`npx`、Streamable HTTP）も手で確認した。Unix のプロセスグループによる停止は未確認。
