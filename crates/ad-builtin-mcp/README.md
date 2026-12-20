# ad-builtin-mcp

Agent Planet がエージェントに出す MCP サーバー。サーバーを作る土台と、組み込みの3つ（ブラウザー操作・デスクトップ操作・会話履歴の検索）がある。SDK は ad-mcp と同じ rmcp 3.12 で、使うのはサーバー側だけ。

## 出し方

| 出し方 | 使う場面 | 入口 |
|---|---|---|
| stdio（子プロセス） | アプリの状態が要らないサーバー | サーバーの実行ファイル `ad-server mcp <name>`（`command::run`）。標準出力にはプロトコルだけを書き、ログは標準エラーに出す |
| Streamable HTTP | チームや橋渡しのように、アプリの状態が要るサーバー | `HttpHost`。ad-server が `/mcp/{id}` に出す |

```text
ad-server mcp desktop [--home <data folder>]
ad-server mcp history --home <data folder> --workspace <folder> [--claude-home <folder>]
ad-server mcp chrome (--home <data folder> | --state <file> --profile <dir>) [--workspace <folder>] [--headless]
```

HTTP の経路は次のように守る。

- 待ち受けは 127.0.0.1 だけ。ad-server は `Host` が自分の宛先でなければ 421 を返す。
- `grant` ごとに、推測できない id と Bearer トークンを作る。id がないときもトークンが違うときも、同じ 403 を返す。どのタスクからの呼び出しかは、呼び出し側の申告ではなく grant で決まる。
- `Origin` ヘッダーのある要求は断る。ブラウザーで開いたページにトークンが漏れても、ツールを呼べないようにするため。
- `revoke` した後の要求は断り、実行中の呼び出しは中断する。セッションは 2 秒後に閉じる。すぐ閉じると、クライアントが応答を自分の期限まで待ち続けるため。
- 呼び出しがなくても、セッションは 24 時間残す。rmcp の既定の 5 分では、子の完了を待つ呼び出しが切れる。

## ツールを足す（チーム・サブエージェント橋渡し・画像生成）

`ToolServer` を実装するか、`ToolSet` にツールを並べる。HTTP で出すときは ad-server の `BuiltinMcp` を使う。

```rust
let server = ToolSet::new("agent-desk-team")
    .instructions("You lead a team.")
    .tool(
        ToolDef::new("wait", "Wait for a child.", schema),
        |arguments, context| async move {
            // context.cancel: クライアントの中断と revoke で立つ。長い待ちは必ず見る。
            ToolOutput::text("done")
        },
    );
let (grant, spec) = app.builtin_mcp.grant("team", Arc::new(server))?;
let spec = spec.with_tool_timeout(Duration::from_secs(6 * 60 * 60)); // 長く待つツールだけ
// 通常タスク（ad-mcp）には ad_server::builtin_mcp::mcp_config(spec)、Claude Code には spec.claude_entry()
app.builtin_mcp.http.revoke(&grant.id); // そのタスクを止めるとき。忘れると grant が残る
```

- `list_tools` は一覧を求められるたびに呼ぶので、設定でツールを隠せる。失敗は `ToolOutput::error` で返し、モデルが理由を読めるようにする。
- `claude_entry` には呼び出しの期限が入らない。Claude Code では、自身のプロセスの `MCP_TOOL_TIMEOUT` で決まる。Codex の設定の形はまだ作っていないので、`ServerSpec::transport` から組み立てる。
- `ServerSpec` と `HttpGrant` の `Debug` はトークンを出さない。ログや保存データにも書かない。

## タスクに渡す組み込みサーバー

`builtin_servers`（旧版 `mcp-servers.js`）が、設定 → 一般 に合わせて一覧を作る。タスクの種類ごとの絞り込み（観測者、ツールを減らしたチームの子など）は呼び出し側で行う。

| 名前 | 設定（既定） | 中身 |
|---|---|---|
| `chrome` | `browserTool`（オン）、`browserHeadless`（オフ） | chrome-devtools-mcp（Node の外部プログラム）を専用の Chrome につなぐ |
| `desktop` | `desktopTool`（オフ）。Windows だけ | PowerShell の helper で画面・マウス・キーを扱う。agent-desktop があれば `ui_*` も出す |
| `history` | `historyTool`（オフ） | 保存済みの会話の検索。読み取り専用 |

出せないサーバーがあるときは、理由を `notices` で返す。別のサーバーに黙って切り替えない。

`ChromeStart` は、誰が Chrome を起動するかを決める。

- `ByHost`（ad-server の通常タスク）: ad-mcp は stdio サーバーをプロセスツリーごと止めるので、サーバーが起動した Chrome は一緒に閉じる。そのためアプリが起動する。`Builtins::chrome` の `ensure` を、ブラウザーのツールを呼ぶ前に毎回呼ぶ。
- `ByServer`（「ブラウザを使う」を選んだ委託・レビューの CL 作業役など）: `ad-server mcp chrome` が中継し、最初のツール呼び出しで起動する。通常の GP・CL タスクにはこのブラウザーを渡さない。

どちらでも、タスクを始めただけでは Chrome は開かない。

ad-server（`src/builtin_mcp.rs`）は通常タスクに次のように登録する。

- `BuiltinMcp::enable(実行ファイル)` を呼ぶまでは、何も渡さない。テストのバイナリが自分自身をサーバーとして起動しないため。
- 利用者の mcp.json に同じ名前のサーバーがあれば、そちらを使い、組み込みは飛ばして知らせる。

### chrome

- データフォルダの `chrome-tool.json`（デバッグ用ポート）と `chrome-tool-profile`（プロファイル）を使う。名前は旧版と同じ。利用者のふだんの Chrome とはサインインを共有しない。
- Chrome は、このプロセスのハンドルを引き継がせずに起動する。標準ライブラリの spawn では Chrome が `ad-server mcp chrome` の標準出力を持ち続け、クライアントに EOF が届かない。
- アプリや `ad-server mcp chrome` を終えても、Chrome は開いたままになる。ただし、呼び出し元の Job Object がプロセスの離脱を許さない場合は、その Job と一緒に終わることがある。

### desktop

- 座標は、最後に撮った画面の画像（1280x800 に収まる大きさ）の画素で指定する。
- helper はスクリプトをデータフォルダの `mcp-desktop` に書いて実行する。作業フォルダをタスクのフォルダにはしない。
- 実行中の呼び出しは、中断されても helper を止めない。ドラッグの途中で止めると、マウスのボタンが押されたままになる。
- `agent-desktop` の状態（画面の文字を含む）は、データフォルダの `desktop-ui` に置く。

### history

- 呼び出しのたびに `settings.json` の `historyTool` を確かめる。
- ツールの入出力と思考は返さない。モデルが指定したパスは開かず、アプリの一覧にある会話だけを読む。
- 通常タスクはこのアプリの保存形式を読む。端末・Codex・チームの記録は旧版の形式を前提にしている。違う形で保存する場合は、`history/store.rs` に読み込みを足す。
- 端末タスクの本文は、記録にある Claude Code の transcript を読む（`--claude-home`、既定は `CLAUDE_CONFIG_DIR` か `~/.claude`）。

## 外部プログラム

| プログラム | 探す場所 | 上書きする環境変数 |
|---|---|---|
| Node.js | `PATH` の絶対パス | `AGENT_PLANET_NODE` |
| chrome-devtools-mcp 1.10.1 | アプリの `node_modules` | `AGENT_PLANET_CHROME_DEVTOOLS_MCP`（`build/src/bin/chrome-devtools-mcp.js`） |
| Chrome / Edge | 既定のインストール先（Chrome を優先） | `AGENT_PLANET_CHROME` |
| agent-desktop 1.0.2 | アプリの `node_modules` の実行ファイル（Windows の x64・arm64） | `AGENT_PLANET_AGENT_DESKTOP` |

どれもタスクの作業フォルダでは探さない。ワークスペースに置かれたプログラムを実行しないため。

## 旧版との違い

- 画像生成（`imagegen`）、サブエージェントの橋渡し（`agent-desk-subagent`）、カスタムモデルの
  作業役（`agent-desk-worker`）はアプリの状態が要るので、このクレートではなく `ad-server` が出す（`gp.rs`、`bridge/`）。チームのツール
  `agent-team` は、定義（`team.rs`）がこのクレートで、実行は `ad-server` の `teams/`。
- `ui_*` は agent-desktop が見つかるときだけ一覧に出す（旧版は常に出し、呼ぶとエラーになる）。
- chrome-devtools-mcp の更新確認を止める（`CHROME_DEVTOOLS_MCP_NO_UPDATE_CHECKS`）。旧版は止めておらず、利用者のホームに書き込み、npm registry に問い合わせる別プロセスが残る。

## テスト

`cargo test -p ad-builtin-mcp`。ad-mcp をクライアントにして、一覧と呼び出しを確かめる。`PATH` に Node.js が必要。デスクトップ操作は `tests/fake/` の代役を使うので、画面は動かない。ad-server への登録は `cargo test -p ad-server --test integration mcp::`。

実物を使うテストは、指定したときだけ動く。

| コマンド | すること | 必要なもの |
|---|---|---|
| `cargo test -p ad-builtin-mcp --test desktop -- --ignored` | 実際の helper で画面とウィンドウ一覧を読む。入力はしない。中身は表示も保存もしない | Windows（`ui_list` の確認には agent-desktop も） |
| `cargo test -p ad-server --test integration mcp:: -- --ignored` | タスクから headless の Chrome を操作する（一時プロファイル、`data:` の URL） | Chrome か Edge、chrome-devtools-mcp |
