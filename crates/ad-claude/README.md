# ad-claude

利用者の `claude`（Claude Code の CLI）を Agent Planet から動かす。使い方は 2 つある。
端末で動かす CL タスクと、画面を持たない `claude -p`。旧版の `server/terminals.js`、
`claude-*.js`、`conversation-watch.js` を移したもの。ad-server は `Manager` を持ち、RPC と
通知、hook の受け口をつなぐだけにする。

## 構成

| 場所 | 内容 |
|---|---|
| `manager/` | CL タスク。起動・再開・設定変更・停止・削除、端末の出力と入力、hook の報告、質問と承認、文章の送信 |
| `pty/` | Windows の擬似コンソール（ConPTY） |
| `screen.rs` | サーバー側の画面の写し（alacritty_terminal、Apache-2.0）。開いた画面には `@xterm/addon-serialize` と同じ種類の出力を渡す |
| `hooks.rs` / `hook_client.rs` | `--settings` に書く hook と、サーバーの実行ファイルがその hook として動くときの処理（`claude-hook` などのサブコマンド） |
| `dialog.rs` / `questions.rs` | 画面の承認ダイアログの読み取りと、`AskUserQuestion` の質問フォーム |
| `transcript.rs` / `watch.rs` / `usage.rs` | 会話ファイルの読み取り（読むだけ）と使用量・料金 |
| `launch.rs` / `skills.rs` | `claude` の場所、環境変数、起動引数、スキルの一覧 |
| `store.rs` | `terminals.json`（旧版と同じキー。会話履歴の検索 MCP もこれを読む） |
| `headless/` | `claude -p`（stream-json）。ターンの順番待ち、追加指示、背景コマンドの待ち（2 時間。監視だけなら 5 分。返答済みなら停止やアプリの終了でも返答は `done` として残し、終了で伝えられなかった分は `take_unheard` で次の起動に渡す）、停止、旧版と同じ形のセッション保存 |
| `auth.rs` | `claude auth status` で支払い方法を調べ、利用者の同意を記録する |
| `usage_limit.rs` | エラーの文章が利用上限を使い切ったことを示すかを判定する（旧版 `leader-usage-limit.js`。単なる HTTP 429 は含めない） |
| `speed.rs` | 画面なしの実行で、返答の文章が届く速さ（`Turn.outputSpeed`、`RunnerEvent::Speed`）。通常タスクの `ad-server` の `tasks/speed.rs` と同じ規則 |
| `fake/` | テスト用の偽の `claude`（端末と画面なしの両方） |

`headless` は、`ad-server` の次の 2 つとチームの Claude の子（`teams/`）が使う。どれも、
Claude Code が知らせた利用上限（`RunnerEvent::RateLimits`）を使用量の画面に渡す。

- サブエージェントの橋渡し（`bridge/`）の Claude Code の子。記録はデータフォルダの
  `subagent-agents/` に置き、子が終わるたびに消す。
- CL タスクのサイドチャット（`side_copies.rs`）。タスクの会話の写し（`--fork-session`）で
  始め、読むだけのツールを渡す（`headless::side_chat_args`）。Code Mode のタスクと会話
  ファイルがないタスクは、会話の抜粋で始める。記録は `side-chat-agents/` に置き、サイド
  チャットと一緒に消す。支払い方法の同意が要る（旧版は確かめていなかった。`-p` は環境変数の
  API キーを確認なしで使うため）。同意はサイドチャット欄でもできる。モデルと推論の深さは、
  利用者がサイドチャット欄で選んだもの、選んでいなければタスクと同じ。画面から来た値は
  `claude` の起動の引数になるので、`manager::check_choice` を通してから渡す。

## 守っていること

- 本物の `claude` はテストでも確認でも動かさない（利用者のアカウントを使うため）。
- 利用者の Claude Code のフォルダは読むだけ。アプリが書くファイルはデータフォルダに置く。
- Agent Planet を起動した側の Claude Code が持つセッション用の環境変数は、起動する
  `claude` に引き継がない。
- 支払い方法を確かめて同意されるまで、画面なしの実行は始めない。
- 非 Windows では端末を開けない（未対応であることをエラーで伝える）。
- 画面なしの料金は、旧版と同じく返答ごとの使用量から出す（返答に使用量がないときだけ
  `result` の合計を使う）。値段の分からないモデルは「無料」にしない。

## 理由のある動き

- **認証の確認をまとめる。** 同時に頼まれた同じ確認（同じ `claude`、フォルダ、環境変数）は
  `claude auth status` を 1 回だけ起動する。表示のための確認（`inspect`）は、実行中の確認にも
  相乗りする。同意の確定と、ターンを始める前の確認は、起動済みの確認には相乗りしない
  （その時点のサインインを確かめるため）。
- **Stop が来ないターン。** 応答が返る前に切れたターンは、どの hook も呼ばない。
  そのため、働いているタスクを 15 秒ごとに調べる。会話ファイルが 30 秒動いておらず終わりを
  示しているか、`sessions/<pid>.json` がそのターンより後の idle を示していれば、idle にする。
  Esc の後も同じ方法で終わりを探す。旧版には定期的な確認がなく、Esc を押すまで「作業中」の
  ままだった。
- **端末の終わり。** 出力の終わり（EOF）を待たずに `exited` を通知する。Windows は
  コンソールを作る間、その側のパイプのハンドルを継承できる状態にする。そのため、同時に
  パイプ付きで起動した別のプログラム（Codex、MCP サーバー、シェルコマンド）がそのハンドルを
  受け継ぎ、EOF がいつまでも来ないことがある。
- **終了を待つ。** アプリの終了は、削除したタスクのプロセスが終わるのも待つ。起動中の
  プログラムのコンソールを閉じた直後にアプリが抜けると、Windows がそのプログラムを残すことが
  ある。
- **attach の順番。** `terminal.attach` の返事（画面の写し）は、それより後の `termData` より
  先に届ける（ad-server の `AfterReply`）。

## 利用上限の切り替え

設定「利用上限の切り替え先」に従う（旧版 `terminals.js` と `normal-fallback-handoff.js`）。
`manager/fallback.rs` は切り替えの状態だけを管理し、行き先の選択と引き継ぎは ad-server が
行う（`claude/fallback.rs`、反対向きは `tasks/handoff.rs`）。

- 利用上限は `StopFailure` の hook から読む。上限を使い切ったと分かる文章のときだけ
  `Event::UsageLimit` を 1 回出す（単なる 429 は含めない）。
- hook は依頼の本文を送らない。代わりに、本文の SHA-256 と、切り替えのためにアプリが
  書いた依頼かどうかを送る。アプリが書いた依頼のターンは、次の切り替えにつながらない。
- 切り替えの間に利用者が元のタスクを操作したら中止する（入力、送信、回答、再起動、設定の
  変更、停止、削除）。端末自身の応答は操作に数えない。裏で動く作業があるときも中止する。
- 元のタスクは、引き継ぎ先へ送る前に切り替え済み（`fallbackTo`）として保存し、Claude Code
  を終了する。それより後は、失敗しても元のタスクを再開しない。依頼が届いている可能性が
  あるため。
- 引き継ぎ先は、依頼を渡し終えるまで一覧にも通知にも出さない。アプリが途中で終わった
  場合は、次の起動で中断（`usageFallbackInterrupted`）として表示する。
- 切り替えで作った CL タスクは、利用者が自分で始めたものではない。そのため、起動の
  たびに、画面なしの実行と同じ支払い方法の同意を確かめる。
- 引き継ぎ先に渡るのは会話の抜粋（新しい順に 24,000 字まで）で、画像を含む会話は
  引き継がない。CL から移る先の通常タスクは読み取り専用にする。通常タスクから CL へ移せる
  のは、フルアクセスのタスクだけ（Claude Code は作業フォルダーの制限を引き継げないため）。
- GP（Codex）タスクの切り替えはない（旧版にもない）。

## CL タスクに渡す MCP サーバー

起動するたびに、`--mcp-config` で `<データフォルダ>/claude-task-mcp/<タスク>.json` を渡す
（`Host::task_mcp`）。このファイルはアドレスの鍵を含むことがある。そのため、プロセスが
終わるか起動に失敗したら消し、その起動だけに許可したもの（`TaskMcp::lease`）も返す。

ad-server が渡すのは次の 3 つで、どれも設定がそう指すときだけ（旧版と同じく、ブラウザーと
会話の検索は渡さない）。

- `desktop`: 組み込みのデスクトップ操作（stdio）。
- `imagegen`: `gp::grant_image_server`。アプリの HTTP で出し、鍵は起動ごとに新しくする。
  項目には `timeout`（ミリ秒、描画の上限 5 分より長い値）を付ける。これがないと、Claude
  Code は返事のない HTTP の呼び出しを 5 分で打ち切る
  （<https://code.claude.com/docs/en/mcp> の「MCP tool execution timeouts」）。
  `MCP_TOOL_TIMEOUT` は設定しない。設定すると、利用者の MCP サーバーを含むすべての呼び出しの
  上限が、未設定なら約 28 時間のところから縮むため。

- `agent-desk-subagent`: サブエージェントを Claude Code 以外の種類のタスクに向ける設定のときの
  `subagent` ツール（`ad-server` の `bridge/`）。鍵は起動ごとに新しくし、`timeout` は 6 時間。
  このとき、旧版と同じく Claude Code 自身の `Agent` / `Task` は使えなくする。
- `agent-desk-worker`: Claude Code が指揮役のカスタムモデル（`Record.custom`）のタスクの `worker`
  ツール。`agent-desk-subagent` の代わりに渡し、`Agent` / `Task` も使えなくする。`--model` は起動の
  たびに設定の指揮役を読み、指示は `claude-custom-models/<id>.md` に書いて渡す。

ターンが終わるたび（Stop、Esc や定期確認で見つけた終わり、作業中のプロセスの終了、
作業中のタスクの削除）に `Host::turn_ended` を呼ぶ。ad-server はそこで
`gp.ordinary_turn_ended()` を呼び、画像に使った Codex アカウントの利用量を読み直す。

## 試し方

- `cargo test -p ad-claude`（偽の `claude` を本物の ConPTY と pipe で動かす）と、
  `cargo test -p ad-server`（`tests/claude.rs`）。
- 画面で試すときは、環境変数 `AGENT_PLANET_CLAUDE` に偽の `claude` を指定する
  （`cargo build -p ad-server --examples` でできる `fake-claude-server.exe`）。指定がなければ、
  PATH の `claude` を使う。
