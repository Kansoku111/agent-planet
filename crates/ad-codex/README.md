# ad-codex

GP（Codex タスク）。同梱の Codex を `app-server` として起動し、stdio の JSON-RPC で話す。
旧版の `server/codex-*.js`、`imagegen*.js`、`chatgpt-usage.js` を移したもの。ad-server は
`Gp`（`src/lib.rs`）を持ち、RPC と通知をつなぐだけにする。

## 構成

| ファイル | 内容 |
|---|---|
| `install.rs` | `node_modules/@openai/codex`（版は `CODEX_VERSION` 固定）の実行ファイルを探す。PATH の `codex` は使わない |
| `home.rs` | `CODEX_HOME`（データフォルダの `codex-home/`）、環境変数、2 種類の app-server の起動引数 |
| `server.rs` | app-server 1 つ分の JSON-RPC。使うときに起動し、5 分使わなければ止める |
| `account.rs` | Codex へのサインイン（ブラウザー / 端末コード） |
| `limits.rs` | ChatGPT の利用上限 |
| `models.rs` | `model/list` |
| `runner.rs` | GP タスク: 会話、承認、質問、追加指示、停止、モデル付け替えでの停止。`runner/` にターンの実行（`turns.rs`）、app-server からの通知と要求（`from_codex.rs`）、終了と停止（`ending.rs`） |
| `items.rs` / `usage.rs` / `input.rs` | 項目の変換、使用量と料金換算、入力（`$skill`、画像） |
| `store.rs` | `codex-tasks.json` と `codex-tasks/<id>.json`（旧版と同じ形） |
| `images.rs` | `generate_image`（直列。ツールの説明と引数の定義もここ） |

app-server は 2 つ。作業用（GP タスク。`work-state/` は残す）と、アカウント用（サインイン・
利用上限・画像生成。`runtime-state/<uuid>/` は停止時に消し、クライアントへの要求はすべて断る）。

## 守っていること

- 利用者の `~/.codex` は使わない。子プロセスには `CODEX_*`、`OPENAI_*`、`CHATGPT_*` を渡さない。
- モデル・アカウントを黙って替えない。`model/rerouted` で別のモデルになったら中断する。
  会話を始めたアカウントと違えば続けない。
- 「持続」は `model/list` が `persistent` を返すモデルで選べる。会話の設定とターンの両方に指定し、会話の開始・再開で選択が反映されなければ送信しない。期限と時計は Codex が管理する。
- 標準より速くて高いサービス階層（`priority`）は使わない（毎ターン `default` を指定する）。
- 実行中だったターンは、次の起動で中断扱いにする。送り直さない。
- app-server の標準エラーは読み捨てる（認証情報が混じり得る）。サインインの URL は記録しない。

## ad-server とのつなぎ

- `ad-server/src/gp.rs`: `Gp` を作り、報告を画面への通知にする。`hello` と catalog の GP の分、
  通常タスク向けのツール。
- `ad-server/src/rpc/codex.rs`: `codex.*` と `chatgpt.usage`（Codex アカウントの利用上限。
  通常タスクの ChatGPT サインインとは別）。
- `ad-server/src/side_copies.rs`: GP タスクのサイドチャット。`Runner::fork` で写し、
  `run_to_start` で質問する。利用者がサイドチャットのモデルを後から変えたときは、
  `Runner::update` でその写しだけを変える。`gp.rs` は、サイドチャット用のタスクの更新を `sideChat` /
  `sideChatTurn` の通知にし、元のタスクを削除したらサイドチャットも削除する。
- テストは `ad-server/tests/gp.rs`（同じ偽の app-server を使う）。
- 実行ファイルは同梱のもの。差し替えるときは環境変数 `AGENT_PLANET_CODEX`、またはデータ
  フォルダの `settings.json` の `codexPath`（画面からは変えられない）に絶対パスを書く。
- 通常タスクには、設定の画像生成がオンのとき `mcp__imagegen__generate_image` を出す。名前は
  旧版の dsh と同じ（画面はこの名前の呼び出しの画像を表示する）。旧版の MCP ツールと同じく、
  権限モードでは制限しない。利用者の MCP サーバーに同じ名前があれば、そちらを使う。
- 自分でプログラムを起動するエージェント（Claude Code のタスク）には、`gp::grant_image_server` で
  同じツールを MCP サーバー `imagegen` としてアプリの HTTP で出す（設定がオフなら None）。
  エージェントが終わったら grant を revoke し、ターンが終わったら `gp.ordinary_turn_ended()` を
  呼ぶ。
- Codex に MCP サーバーを渡すときは、`gp::codex_mcp_entry` で `ServerSpec` を `mcp_servers` の
  1 項目にする。GP タスクの記録には `http_headers`（grant のトークン）を保存しないので、HTTP の
  サーバーはアプリを起動し直したら設定し直す。
- GP タスクに渡す Agent Planet の MCP サーバーは、サブエージェントの橋渡し
  （`agent-desk-subagent`、`ad-server` の `bridge/`）だけ。Codex が指揮役のカスタムモデルの
  タスクは、代わりに `agent-desk-worker`（`worker` ツール）を渡す。Codex 自身のサブエージェント
  （`multi_agent`）はいつもオフなので、旧版と同じく同じ種類（Codex）の子も橋渡しで動かす。
  `codex.task.send` のたびに、いまの設定に合わせて付け外しする。付けたサーバーは承認なしで
  使え（`trusted_mcp`）、開発者向けの指示（`mcp_guidance`）でそのツールを使うよう伝える。
  鍵はアプリを起動している間、タスクごとに 1 つ。MCP の設定が変わった会話は、次のターンで
  `thread/unsubscribe` してから `thread/resume` し直す（読み込み済みの会話は resume の設定を
  無視するため）。
- 橋渡しの Codex の子は `NewTask { unattended: true, subagent, .. }` で作る。`unattended` は
  承認を求めない（`approvalPolicy: never`）。画面には出さず、終わったら削除する。アプリが
  途中で終わって残った子は、次の起動で削除する。
- チームのリーダーと子は `NewTask { team, .. }`（`{id, role: "leader"}` か `{id, childId}`）で
  作る。子は `unattended` にしない。承認は届き、`ad-server` の `teams/` がリーダーへ中継する。
  子の質問（`request_user_input`）は旧版どおり無効（ターンの中で返事を待たせない）。
- 利用者のカスタム指示は `Options::instructions` がタスクごとに返す。チームの「パーソナライズ」で
  渡さないタスクには空を返す。

## サイドチャット用の会話の複写

`Runner::fork` は、GP タスクの会話を `thread/fork` で写した読み取り専用のタスクを作る
（承認は求めず、MCP サーバーは付けない）。

- モデルと推論の深さは、呼び出し元が選べばそれ（深さがなければモデルの標準）、選ばなければ
  元のタスクと同じ。
- 作業中のタスクは、終わった最後のターンまでを写す（Codex は途中のターンを写せない）。
  最初のターンがまだ終わっていなければ、何も写さず、新しい会話で始める。
- 会話を始めたアカウントと違うか照合できなければ、写さない。
- 写した直後の会話は `thread/fork` の少ない設定で読み込まれていて、resume の設定は無視される。
  そのため、最初のターンで `thread/unsubscribe` してから resume し、ほかの会話と同じ設定
  （`multi_agent` を切るなど）にする。旧版はこれをしていなかった。

## 旧版との違い

- タスクを削除すると `codex-tasks/<id>.json` も消す（旧版は残した。画面は「履歴を削除します」と
  言う）。Codex 側の会話は残す。
- 実行していないタスクの会話はメモリに持たず、開くときに読む。
- 起動時は、以前サインインしていた場合（`codex-home/auth.json` がある。中身は読まない）だけ
  Codex を起動して利用上限を読む。
- 利用上限の取得が認証切れ（401）で失敗したら、Codex に `account/read` の `refreshToken: true` で
  更新を頼み、サインイン中なら一度だけ取り直す。認証ファイルはアプリで読まない。
- サインイン待ちの app-server が落ちたら、待ち続けずにエラーにする。
- `chatgptUsage` の `signed-out` には `message` を付けない（画面は自分の案内文を出す）。
  サインインしたことがなければ、利用上限を聞かれても Codex を起動しない。
- モデル一覧の 6 時間ごとの読み直しはしない。サインイン先が分かったときと、`codex.models`
  （GP の画面を開くと呼ばれる）で読む。
- 古いチームのリーダーを削除すると、そのタスクだけを消す（チームがないため）。ほかの担当は
  旧版と同じく断る。
- 壊れて退避した記録は、起動時のお知らせに出す。
- 移していない: 出力速度の表示、チーム（旧版から残ったタスクの印は保存したまま扱う）。

## Codex の版を上げる

設定 → 情報の「Codex（同梱）」の行は、npm に新しい版があると知らせる（画面からは上げられない）。
上げるときは次の順に行う。

1. `package.json` と `install.rs` の `CODEX_VERSION` を同じ版にする。
2. 一時フォルダを `CODEX_HOME` にして、`codex app-server generate-json-schema --experimental
   --out <dir>` を実行し、`schema/` の同じ名前のファイルを置き換える。
3. `cargo test -p ad-codex` を通す（偽の app-server と照合する。送る内容がスキーマに合わなければ
   失敗する）。
4. `cargo test -p ad-codex --test real_codex -- --ignored --nocapture` で、本物の実行ファイルとの
   ハンドシェイク・モデル一覧・スキル一覧を確かめる（ログインしない。モデルへの要求は送らない）。
5. `cargo test -p ad-server --test gp_real_codex -- --ignored --nocapture` で、本物の Codex が
   `codex_mcp_entry` の形（HTTP と stdio）で MCP サーバーに届くことを確かめる（同じ条件）。
6. ソースから使う場合は「ビルドして再起動」で本体も入れ替える。古い本体は新しい同梱版を
   起動できないため、GP・画像生成・利用上限の取得ができなくなる。

## テスト

`tests/fake/app-server.mjs`（Node）が台本どおりに応える。ターンの本文の最初の単語で台本を選ぶ。
やり取りはすべて記録し、`schema/` と照合する（スキーマに無い項目名も失敗にする）。
モデルの API もネットワークも使わない。
