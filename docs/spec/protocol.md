# 画面とサーバーのプロトコル仕様（旧版の書き出し）

- 出典: 旧版 `F:\Agent-Desk-DSH`（コミット `6a1613b`）。以下の `ファイル:行` は旧版のもの。サーバーのファイルは `server/` を省く。
- 新版は `web/` を流用するので、ここに書く形はそのまま保つ。型名は `web/src/types.ts` のもの。
- コードと旧版の docs が食い違う場合はコードを正とした。
- 照合（2026-11-29）: サーバーの RPC ハンドラーは 117 個で重複なし。画面が文字列で直接呼ぶ 107 個はすべてサーバーにある（`terminal.choose` / `terminal.respond` は別の書き方で呼ぶ）。通知イベントはサーバーの送信側と画面の受信側（`web/src/store.ts` の `handleFrame`）が 37 種類で一致した。

## 0. 先に決める必要があること

| 項目 | 内容 |
|---|---|
| 権限モードの名前 | 画面・旧データ・プロトコルは `read-only` / `workspace-write` / `danger-full-access`。`ad-core` の `PermissionMode::FullAccess` は今のままだと `full-access` に直列化される。`#[serde(rename = "danger-full-access")]` が必要（統合担当へ依頼）。 |
| `toolMode` | `native`（組み込みのツール）か `ptc`（`js` ツール、`docs/ptc.md`）。`thread.create`・`thread.update` で指定し、`ThreadSummary.toolMode` は保存した値をそのまま返す（無い・不明な保存値は `native`）。`ptc` は Node.js が要り、無いときは作成・変更が理由つきのエラーになる（`native` に落とさない）。使えるかどうかは hello の `app.ptc`（`{available, nodeVersion?, reason?}`、新版で追加）。画面の下書きの初期値は設定の `defaultToolMode`（新版で追加。未選択なら `native`）。実行中は変えられない。サイドチャット・プリセットの担当は `native` のまま。チームのタスク（通常タスクのリーダーと子）はチーム設定の `toolMode` に従い、`thread.update` での変更は断る（`team.update` で変える。実行中は断る）。作成キーの指紋は旧版どおり `toolMode ?? "ptc"` で計算する。 |
| 対象外の RPC | `team.observerTurns`、`team.observerMessage`、`POST /api/team-observer`。`ab` 系は旧版でも削除済み。旧版の画面が使っていなかった `workspace.pick`、`workspace.add`、`codex.account`、`catalog.refresh` も作らない（フォルダーは `folder.pick` で選んで `project.create` で加える）。 |

## 1. 接続

### 1.1 受け口と認証

- サーバーは 127.0.0.1 で待ち受ける。既定ポートは 47130（`--port` / `AGENT_DESK_PORT`）。使用中が続けば空きポート（`http-routes.js:247-257`）。
- 起動 URL は `http://127.0.0.1:<port>/?t=<token>`。token は乱数 24 バイトの hex。引き継ぎ起動では前の token を使う（`index.js:1090`）。`<home>/server.json` に `{port,token,pid}` を書く（`index.js:1193`）。
- 許可する Host は `127.0.0.1:<port>` と `localhost:<port>`（`index.js:1093`）。不一致は HTTP 421。
- スマホ用（リモート）は別の受け口（既定 47131、`--remote-port` / `AGENT_DESK_REMOTE_PORT`）。Tailscale のアドレスで待ち受け、token は `<home>/remote.json`。許可 Host はそのアドレス、MagicDNS 名、短い名前（`remote.js:337-353`）。
- 起動オプションは `--dev`、`--no-open`、`--keep-alive`（`index.js:86-99`）。

### 1.2 WebSocket（`websocket.js`）

- URL は `ws://<host>/ws?t=<token>`。token は定数時間で比べる。
- Origin の確認（`websocket.js:26-56`）:
  - ローカル: `http://127.0.0.1:<port>` か `http://localhost:<port>`（`--dev` では 5173 も可）で、Host も許可リストにあること。
  - リモート: Host が許可リストにあり、`origin === "http://" + host`。
  - 失敗は 403、URL が壊れていれば 400。
- `maxPayload` は 16MB（添付を base64 で送るため）。旧版の permessage-deflate（リモートのみ）は新版（axum・tungstenite）では使えない。代わりに新版のスマホは URL に `z=gzip`（ブラウザに `DecompressionStream` があるとき）と `d=1` を付けて、通信量を減らした送り方を頼む（下の 1.3 の「スマホの省データ」）。
- 新版のリモート接続では、送受信を別タスクに分離し、20 秒ごとの WebSocket Ping（送信キューより優先）、フレームサイズに応じた書き込みタイムアウト（基準 30 秒・上限 180 秒）、65 秒無通信での切断を行う（`crates/ad-server/src/ws.rs`）。
- close コード: 1011 `initial state unavailable`（hello を作れない）、4001 `remote access ended`（リモートを切った。`index.js:1116-1118`）。

### 1.3 フレーム

| 向き | 形 |
|---|---|
| 画面→サーバー（要求） | `{"id": <安全な整数>, "type": "<メソッド名>", ...引数}`。引数は入れ子にせず同じ階層に置く。形が不正なフレームは黙って無視する。 |
| サーバー→画面（成功） | `{"id": n, "ok": true, "result": <値または null>}` |
| サーバー→画面（失敗） | `{"id": n, "ok": false, "error": "<利用者に見せる日本語の文>"}` |
| サーバー→画面（通知） | `{"event": "<名前>", ...中身}`（中身は同じ階層に置く。`id` を付けない） |

- ハンドラーは並行に実行するので、応答の順は要求の順と違ってよい。
- 新版の送信キューは 3 層（`crates/ad-server/src/hub.rs`）:
  1. `hello`・RPC 応答・軽量な状態通知（`thread`・`team`・`sideChat`・`settings` 等）は同一 FIFO キューで順序を保つ。
  2. 端末出力（`termData`・`termReset`・`termSize`）は別キューに分離し、512KB を超えた場合は古い `termData` から破棄する。
  3. 重い全体スナップショット通知（`turn`・`codexTurn`・`agyTurn`・`agentTurn`・`sideChatTurn`・`subagent`・`*Speed`）は後順位で送り、未送信の同一キーは最新で上書き集約する（フルターン到着時は対応する未送信 `*Speed` も破棄）。どの窓・スマホも見ていないタスクの turn 系（`turn`・`codexTurn`・`agyTurn`・`agentTurn`・`sideChatTurn`）は、サーバーが作る前に省く（`Hub::watched`。走っている turn は数 MB になり、60ms ごとに作り直していたため）。スマホへは 0.5 秒（省データがオンなら 2 秒）に 1 回だけ送る。ただし終わった turn（`status` が `running` 以外）はすぐ送り、1 と同じキューの通知・応答が入ったときも、待っている分をすぐ送って 0.2 秒は間を空けない（承認待ちや終了の通知のあとに、それを映す turn が遅れないように）。
- スマホの省データ（新版、`crates/ad-server/src/ws.rs`）:
  - `z=gzip`: 1KB 以上のフレームを gzip で圧縮してバイナリのメッセージで送る。画面は届いた順に展開してから扱う（展開待ちのあいだに届いたテキストのフレームも後ろに並べる。応答が先の通知を追い越さないため）。
  - `d=1`: 3 のスナップショット通知を、同じキーで前に送った文字列との差分 `{"event":"delta","key","at","cut","text","length","done"}` で送る。画面は前の文字列の `at` から `cut` 文字（UTF-16 の単位）を `text` に置き換え、長さが `length` になることを確かめてから、元の通知として扱う。キーの最初の差分は空文字列が元。`done`（終わった turn）なら両側とも文字列を忘れる。サーバーは最近送った 16 キー、画面は 32 キー分を持ち、古いものから捨てる（同じ順に使うので、サーバーが元にする文字列は画面に必ず残っている）。合わなければ画面は接続し直し、すべて読み直す。走っている turn は数 MB でも、前の送信との違いは末尾の数語のため。
- 要求に `etag`（文字列）を付けると、成功の応答に結果の `etag` が付く。前の応答の `etag` を付けて、結果が同じなら `{"id": n, "ok": true, "same": true}` だけを返す（新版。画面の `requestCached` が前の結果を使う）。会話をまるごと返す読み込み（`thread.get`・`codex.task.get`・`agy.task.get`・`team.childTurns`・`subagents.list`・`sideChat.get`・`preset.get`）は、タスクを開き直すたび・画面に戻るたびに呼ぶが、たいてい変わっていないため。
- 未知のメソッドは `unknown request: <type>`。画面はこの文字列を「サーバーが古いまま動いています…起動し直してください」に置き換える。
- 終了処理中は `アプリを終了しています`。
- 画面は **数値の `id` を持つフレームをすべて応答とみなす**。通知に数値の `id` を入れてはいけない。`agentTurn` などの `id` はタスク ID の文字列なので問題ない。

### 1.4 リモートで拒否するメソッド（PC_ONLY、`websocket.js:11-15`）

`workspace.pick`（新版にはない） `folder.pick` `workspace.open` `file.open` `system.openUrl` `chatgpt.login` `codex.login` `codex.cancel` `codex.logout` `chatgpt.logout` `remote.set` `remote.rotate` `remote.recheck` `remote.allowFirewall` `updates.installApp`

エラー文は `この操作は PC の Agent Desk で行ってください`。`app.restart` は両方の受け口で使える。

新版はこの一覧に加えて `chatgpt.cancel` も拒否する（`crates/ad-server/src/ws.rs`）。

## 2. 画面側の約束事

### 2.1 `web/src/rpc-client.ts`

- `id` は接続をまたいで増える連番。
- 失敗の種類は 2 つ。`TransportError`（`code: CONNECTION_LOST`。切断・タイムアウト。**届いたかどうか分からない**）と `RequestError`（`REQUEST_REJECTED`。サーバーが `ok:false` を返した）。送信の確定判断はこの区別に頼る。したがってサーバーは、受理したのに `ok:false` を返してはいけない。
- 接続の付け外しで、待ち中の要求はすべて失敗になる。変更系の要求は自動で再送しない。
- タイムアウトした要求の遅れた応答は捨てる。
- 新版で追加: `web/src/rpc-methods.ts` の `RpcMethods` に載せた要求は、`request`・`act` の呼び出しで名前・引数・応答を型で確かめる（型引数を付けて呼ぶと確かめないので、テストが断る）。載せた要求ごとに `web/tests/contracts/<名前>.json` に引数と応答の記録を置く。`cargo test -p ad-server --test integration contracts::` が新しいサーバーに送って応答を記録と比べ、`web/tests/contracts.test.mjs` が記録を画面の型と比べる。応答を意図して変えたら `UPDATE_CONTRACTS=1 cargo test -p ad-server --test integration contracts::` で記録し直す。今は `settings.update` だけ。

### 2.2 token の保存と再接続（`web/src/store.ts`）

- `?t=` の token は、ローカルでは sessionStorage `agent-desk-token` に入れて URL から消す。リモート（hostname が `127.0.0.1` / `localhost` / `[::1]` 以外）では localStorage `agent-desk-remote-token` に入れ、URL にも残す。
- open する前に閉じたら `GET /api/auth?t=` を呼ぶ。403 なら状態を `revoked` にして token を捨てる。
- それ以外は 400ms × 2^n（n は 6 まで）で再接続する。`visibilitychange` / `online` / `pageshow`（persisted）で画面が表示されているときは、接続がなければすぐにつなぐ。開いている接続は `state.ping` で確認し、応答（エラー応答も含む）があればそのまま使う。5 秒以内に応答がない接続はつなぎ直す。RPC が `TransportError` で失敗したときも、ソケットが `OPEN` のままなら疎通を確認する。
- 画面のメモリ消費を抑えるため、非表示タスクの会話キャッシュは直近 4 件までに制限し、別タスクへ移動したときも表示を保ったまま裏で再取得する。`thread.create` は `createId` による冪等性があるため 30 秒のタイムアウトを付ける。

### 2.3 hello を受けたとき

1. `app.uiBuild` が前の接続と違えばページを再読み込みする。
2. 開いている画面に属する会話は表示を保ったまま（再接続で一瞬「読み込み中…」に戻らないようにする）、それ以外のタスクのキャッシュ（`turns`、`agentTurns`、`codexTurns`、`agyTurns`、`codexPermissions`、`subagents`、`sideChats`）を捨てる。
3. いまの画面の対象 ID を `state.watch` でサーバーへ伝え、なくなったタスクの送信待ちを捨てて、残りを送り直す（`flushQueues`）。
4. 開いている画面を取り直し、端末は attach し直す。

窓が 5 秒以上隠れている間（最小化、ほかの窓に覆われた、スマホでアプリが裏に回った）は `state.watch` を空にし、詳細通知を受け取らない。表示に戻ったら対象 ID を送り直し、4 と同じく開いている画面を取り直す（`web/src/store.ts` の `away`）。

その後の更新の当て方:

- `turn` / `agentTurn` / `codexTurn` / `agyTurn` は、**読み込み済みの一覧がある場合だけ** turn の `id` で upsert する。turn は毎回まるごと届く（`web/src/turn-updates.ts` の `shareTurn` が変わらない項目の参照を保つ）。item の `type`+`id` が安定していること。
- `thread` 通知が来るたびに、そのタスクの送信待ちを処理する。作成直後に届いた通知は、後から届く作成応答の古い状態で上書きしない。
- サーバーは中身を読んでから応答を返すので、先に届いた通知のほうが応答より新しいことがある。`thread.get` / `team.childTurns` / `codex.task.get` / `agy.task.get` / `subagents.list` / `sideChat.get`（委託の画面の `preset.get` も）では、取得中に届いた対象の通知を、取得結果の上にもう一度当てる（新版。`loadUnderFrames`）。

### 2.4 新規タスクの冪等性（`web/src/create-intent.ts` と `thread.create`）

- 画面は引数の JSON から FNV-1a 64bit の指紋を作り、同じ指紋の未完了分があれば同じ `createId`（UUID v4）を使い回す。sessionStorage `agent-desk-pending-create-intents` に `{version:1,intents:[{id,fingerprint}]}` を置く。成功したら消す。
  - `http://`（リモート）では `crypto.randomUUID` が使えないので、`getRandomValues` で作っている。
- サーバーは `createId` があれば、次の指紋（SHA-256）を作って `threads.createWithFirstMessage`（`threads.js:498-554`）に渡す。
  - `sha256(JSON.stringify({workspace: path.resolve(workspace), model: model ?? null, effort: effort ?? "", permissionMode: permissionMode ?? "workspace-write", toolMode: toolMode ?? "ptc", text, images, plan?}))`
- 同じ `createId` で指紋が違えば拒否する。指紋が同じなら作り直さず同じタスクを返す。作ったタスクが削除済みなら `removed: true` を返し（画面はそのタスクを開かない）、状況により「作成済みタスクは削除済みです」。
- 受領記録 `createReceipts: [{createId, payloadHash(64 桁 hex), threadId, deleted}]` は `threads.json` に保存し、再起動後も有効。

### 2.5 送信待ちと受領確認（`web/src/outbox.ts`）

送信待ちの 1 件は `{id(UUID v4), text, images, plan?, phase: "queued"|"sending"|"uncertain"|"failed", operation?, error?}`。sessionStorage `agent-desk-queued` に `{<threadId>: [...]}` で保存し、保存できなければ受け付けない（送らない）。

| 状況 | 画面の動き |
|---|---|
| 送る条件 | タスクが `idle`（`error` では先頭の「今すぐ送信」や再試行で手動送信できる）。タスクごとに 1 件ずつ。先頭を取り消したときも次の送信を判定する。RPC のタイムアウトは 30 秒。 |
| `idle` 通知の直後に別の作業が始まった | `thread.send` に `deferIfBusy:true` を付け、未受領の `busy` なら同じ ID で `queued` に戻し、次の `idle` を待つ。 |
| `sending` / `uncertain` が残っている | `thread.messageStatus` で照合する。`accepted` → 消す、`missing` → `queued` に戻す、それ以外 → `uncertain`。`uncertain` は自動で再送しない。 |
| 割り込み（steer） | タスクが `running` のときだけ。`{steered:false}` が返れば `queued` に戻す。新版の通常タスクは、再試行の待機中や文脈超過の要約中に受け付けた割り込みも、次のモデルへの再要求に含める。 |
| `RequestError` | 照合して、残っていれば `failed`。 |

新版（Rpi の通常タスク）では、作業中のタスクに送るとき（`status === "running"`）は `thread.send` に `queue:true` を付ける（`deferIfBusy:true` も付ける。古いサーバーは `{status:"busy"}` を返すので、その場合は上の表のとおり `idle` を待つ）。

- サーバーは実行中のターンがあればメッセージをタスクの `queued` リスト（`threads.json`、`ThreadSummary.queued`）に保存し、`{status:"queued", messageId}` を返す。画面はそれを受領として送信待ちから消す。同じ ID・同じ内容の再送は同じ応答を返し、内容が違えば拒否する。
- ターンが終わると（`error` で終わった場合も）、サーバーが先頭を次のターンとして始める。ウィンドウを閉じていても、別の端末で見ていても、アプリを再起動しても続く（起動時に保存された `queued` を始める。終了処理中は始めず次回に残す）。最後のウィンドウが閉じても、サーバーは始められる `queued` がある間は終了しない（`exit_when_idle`）。
- 画面からの操作: `thread.steerQueued` は待っているメッセージを実行中のターンへの割り込みにする（コマンド・/goal は `{steered:false}`）。`thread.dropQueued` は取り消す（先頭を消すと、待っていれば次を始める）。`thread.retryQueued` は開始できなかったメッセージをもう一度試す。
- ターンを始められなかったメッセージには `queued[].error` が付き、先頭にある間は後ろも始まらない（画面に理由と「再試行」「×」を出す）。
- `thread.messageStatus` は待機中の ID を `{status:"accepted", kind:"send", queued:true}` と返す。

サーバー側の義務（`threads.js`）:

- `messageId` ごとの受領記録 `{messageId, payload:{text,images}, status:"accepted"|"pending", kind:"send"|"steer", turnId}` をタスクの会話ファイルに持つ。
- 同じ ID で中身が違えば拒否する。ID は UUID（小文字にそろえる）。同じ ID・同じ中身の再送は、もう一度実行せず前の結果を返す。
- `threads.json` の書き込みと会話の保存が終わってから `accepted` を返す。
- steer は `pending` を保存してから実行側に渡す。渡した後の保存に失敗したら `{status:"uncertain"}`（会話の steer 項目は `delivery:"uncertain"`）。
- `thread.send` / `thread.steer` は `plan` を受け付けない（`thread-utils.js:12-19`。Plan は削除済み）。

## 3. 接続直後の hello

接続したらすぐに `{"event":"hello","state":<AppState>}` を送る（`websocket.js:102-113`）。`settings` は送る直前に読み直す（組み立て中の変更を取りこぼさないため）。同じ内容は `state.get` でも返る。組み立ては `index.js:933-964` の `fullState`。

| キー | 型（types.ts） | 中身 |
|---|---|---|
| `app` | `AppState["app"]` | `version`、`dshVersion`（新版は送らない）、`platform`（Node の値。`win32` など）、`dataDir`、`myPc`、`uiBuild`、`remote`（この接続がスマホか）、`codeModeConsented` |
| `settings` | `Settings` | `data-formats.md` の settings.json。画面の型にない `favoriteSkills`、`fastModePeriods` も入る |
| `accounts` | `Accounts` | `index.js:189-219`。`chatgpt{signedIn,email,plan:null,official,planEnabled,expiresAt,needsOfficialLogin}`、`codex`（Codex の `account/read` の状態）、`claude{configured,masked,workspaceId}`、`claudeAdmin`、`deepseek`、`opencodeGo`、`commandCode{…,modelsCheckedAt,modelsFailed,modelsSkipped}`、`localLlm{configured,keyed,masked,keyedConnections?}`（追加接続のキーは設定済み ID だけ）、`error`。**鍵の本体は送らない**（伏せ字だけ） |
| `catalog` | `Catalog` | `index.js:344-349`。`providers`、`models:[{value,provider,id,name,description,retired?,contextWindow?,maxContextWindow?}]`（Rpi は既定と最大のサイズを返す）、`contextOptions`（選択候補）、`effortsByModel`、`fallbackEfforts`（`low`/`medium`/`high`） |
| `threads` | `ThreadSummary[]` | 通常タスク |
| `terminals` | `TerminalSummary[]` | Claude Code の端末タスク（CL） |
| `codexTasks` | `CodexTaskSummary[]` | GP タスク。サブエージェントの子は除き、チーム等が持つものは含む |
| `codexModels` | `CodexModel[]` | |
| `agyModels` | `AgyModel[]` | 新版のみ。利用者の `agy models` が返した `{id,name}`。`catalog` には入れない（下の注） |
| `agyStatus` | `"loading"\|"missing"\|"failed"\|"ready"` | 新版のみ。agy を確かめている途中、見つからない、一覧を取れなかった、取れた |
| `agyVersion` | `string \| null` | 新版のみ。インストール済みの agy のバージョン。不明または未検出なら `null` |
| `agyTasks` | `AgyTaskSummary[]` | 新版のみ。AG タスク（チームのリーダーは `team:{id, role:"leader"}` 付き） |
| `teams` | `TeamSummary[]` | |
| `taskPresets` | `TaskPresetRun[]` | |
| `handoffs` | `string[]` | 引き継ぎ文を作成中の `kind:id` |
| `runtime` | `Record<PermissionMode,"stopped"\|"starting"\|"ready"\|"failed">` | dsh プロセスの状態。新版では常に `ready` でよい |
| `login` | `LoginState` | ChatGPT ログインの進行 |
| `codexLogin` | `LoginState` | リモートには常に `{phase:"idle"}` |
| `chatgptUsage` | `ChatGptUsage \| null` | |
| `claudeLimits` | `ClaudeLimits \| null` | |
| `usage` | `UsageState` | `{local, claude}` |
| `openTargets` | `{terminal: boolean}` | 「ターミナルで開く」が使えるか |
| `permissionModes` | `PermissionMode[]` | `["read-only","workspace-write","danger-full-access"]` |
| `updates` | `Updates` | 新版は `agy`（`claude` と同じ `{installed, available, error, updating}`）も持つ |
| `modelUpdate` | `ModelUpdate` | `index.js:319-342` |
| `remoteAccess` | `RemoteAccessState` | リモートの閲覧者には `{enabled:true,phase:"listening",viewer:true}` だけ（`index.js:926-930`） |

不透明な値の形: `catalog.models[].value` は文字列 `["<provider>","<id>"]`（JSON 配列を文字列にしたもの）。Codex は `codex:<id>`（provider `codex`、`templates:[]` を追加）、Claude Code は `claude:<id>`、カスタムモデル（新版）は `custom:<id>`（設定 → カスタムモデルの組。指揮役の種類のタスクのモデル選択欄に出し、新規の通常タスクの欄にはすべて出して指揮役の種類のタスクを開く。ターンは指揮役のモデルで動く。通常・CL・GP の作成や更新で組を明示し `effort` を省くと、設定済みの `orchestratorEffort` を初期値に使う。組を指定し直さない限り、タスクで変更したレベルを保つ。消えた組を選んだタスクは別のモデルで動かさずに止まる）、Antigravity は `agy:<id>`（ID に推論レベルを含む。委託・独立レビューの担当、サブエージェント、チームの子とリーダー、カスタムモデルの指揮役（AG タスク）と作業役に使う。Antigravity の規約は、そのハーネスを外部のエージェントループの生のモデルとして使うことを禁じる。このアプリ自身のループに差し込むことになる通常タスクのモデルとフォールバック先には使わない。AG タスクとリーダーは AGY 自身のループで動く）。表示名は `catalog.js:7-15` の `PROVIDER_LABELS`（`openai-codex`、`anthropic`、`deepseek-official`、`opencode-go`、`command-code`、`command-code-claude`、`local-llm`）。

## 4. 通知イベント

`broadcast` は `index.js:624-631`。「PC のみ」はリモートに送らない。

### 4.1 全画面に送るもの

| event | 中身 | いつ（実装） |
|---|---|---|
| `thread` | `{thread: ThreadSummary}` | 作成・更新・使用量の確定（`index.js:645-649`） |
| `turn` | `{threadId, turn: Turn}` | 会話の更新。turn 全体を送る。ストリーミング中は 60ms にまとめる（`threads.js:460-474`、`index.js:650-653`） |
| `turnSpeed` | `{threadId, turnId, speed: OutputSpeed \| null}` | 出力速度。`state:"done"` は turn 全体として送り保存する（`threads.js:481-489`、`index.js:654`） |
| `removed` | `{threadId}` | タスク削除（`index.js:655-659`） |
| `subagent` | `{threadId, subagent: SubagentInfo}` | サブエージェントの更新。`threadId` はどの種類のタスクでもよい（`index.js:661-671`）。新版では、サブエージェントのパネルを閉じている画面（`state.watch` の `subagentItems: false`）には `items` を空にして `itemsOmitted: true` を付けて送る。画面は持っている `items` を残し、パネルを開いたら `subagents.list` で読み直す |
| `terminal` / `terminalRemoved` | `{terminal: TerminalSummary}` / `{terminalId}` | `index.js:682-686` |
| `team` / `teamRemoved` | `{team: TeamSummary}` / `{teamId}` | `index.js:692-693` |
| `agentTurn` / `agentTurnSpeed` | `{id, turn: Turn}` / `{id, turnId, speed}` | 画面を持たない Claude の子（チーム、プリセット）の会話（`index.js:523-524, 589-590`） |
| `sideChat` / `sideChatTurn` | `{kind, id, chat: SideChatSummary \| null}` / `{kind, id, turn}` | `index.js:529-530` |
| `codexTask` / `codexTurn` / `codexTurnSpeed` | `{task: CodexTaskSummary}` / `{taskId, turn}` / `{taskId, turnId, speed}` | サイドチャット用のタスクは送らない（`index.js:564-567`） |
| `codexTaskRemoved` | `{taskId}` | `index.js:568-571` |
| `codexModels` | `{models: CodexModel[]}` | `index.js:581-584` |
| `agyModels` | `{models: AgyModel[], status, version}` | 新版のみ。起動時と `updates.check` で agy を確かめ終えたとき（`status`・`version` は `agyStatus`・`agyVersion` と同じ） |
| `agyTask` / `agyTurn` / `agyTaskRemoved` | `{task: AgyTaskSummary}` / `{taskId, turn}` / `{taskId}` | 新版のみ。AG タスク。`agyTurn` は文章の途中経過で 60ms ごとに送る |
| `taskPreset` | `{run: TaskPresetRun}` | `index.js:607` |
| `handoffs` | `{handoffs: string[]}` | 作成の開始・終了時に一覧を置き換える |
| `catalog` | `{catalog: Catalog}` | `index.js:584, 672-676, 889` |
| `modelUpdate` | `{modelUpdate: ModelUpdate}` | `index.js:463, 675, 791-897` |
| `runtime` | `{runtime}` | `index.js:677, 795, 819` |
| `accounts` | `{accounts: Accounts}` | `index.js:639, 715, 919` とアカウント系の RPC |
| `login` | `{login: LoginState}` | `index.js:636-638` |
| `codexLogin` | `{codexLogin: LoginState}` | **PC のみ**（`index.js:708-711`） |
| `chatgptUsage` | `{usage: ChatGptUsage}` | `index.js:704-706` |
| `claudeLimits` | `{limits: ClaudeLimits}` | `index.js:537-541` |
| `usage` | `{usage: UsageState}` | `index.js:749-751` |
| `updates` | `{updates: Updates}` | `index.js:896` |
| `remoteAccess` | `{remoteAccess: RemoteAccessState}` | **PC のみ**（`index.js:931`） |
| `settings` | `{settings: Settings}` | `index.js:972-975` |
| `notify` | 下の表 | 画面の通知（`web/src/notification.ts`） |

`notify` の形（チームの子の分は送らない。`index.js:573-580, 679-696, 765-767`）:

| `kind` | ほかのキー |
|---|---|
| `turn-finished` | `threadId`, `title`, `status`。端末タスクは `terminal:true` を付け、失敗時だけ `status:"error"` |
| `approval-needed` | `threadId`, `title`, `tool`（端末は `terminal:true`）。チームの停滞は `codex`, `terminal`, `threadId`, `taskId?`, `status?`, `title` |
| `codex` | `taskId`, `title`, `status:"approval"\|"done"\|"error"\|"cancelled"` |
| `agy` | 新版のみ。`agy:true`, `taskId`, `title`, `status`（`codex` と同じ値） |
| `team-ask` | `codex`, `terminal`, `threadId`, `taskId?`, `status?`, `title` |

行き先は `agy`（または `kind:"agy"`）→ AG、`codex`（または `kind:"codex"`）→ GP、`terminal` → 端末、それ以外 → 通常タスク。ID は `taskId ?? threadId`。チームの停滞と `team-ask` は、AG リーダーなら `agy:true` と `taskId` を付ける。

### 4.2 特定の接続だけに送るもの（端末）

`terminal.attach` した接続にだけ送る（`index.js:160-162`）。

| event | 中身 | 実装 |
|---|---|---|
| `termData` | `{terminalId, data}`（端末の出力） | `terminals.js:575` |
| `termSize` | `{terminalId, size:{cols,rows}}` | `terminals.js:669` |
| `termReset` | `{terminalId}`（画面を捨てて attach し直す） | `terminals.js:1008` |
| `termConversation` | `{terminalId}`（会話表示の更新あり。`terminal.conversation` で `watch:true` にした接続だけ） | `terminals.js:114` |

切断すると attach と watch は外れる（`websocket.js` の close で `terminals.dropClient`）。

## 5. RPC 全メソッド

`?` は省略可。戻り値の `null` は `result: null`。

### 5.1 通常タスク・添付・スキル（`rpc-handlers-threads.js`）

| メソッド | 引数 | 戻り値 | 行 |
|---|---|---|---|
| `thread.get` | `{threadId}` | `{thread, turns: Turn[]}` | :42 |
| `thread.create` | `{workspace, model?, effort?, permissionMode?, toolMode?, text, images, createId?}` | `{thread, removed?}` | :73 |
| `thread.messageStatus` | `{threadId, messageId}` | `{status:"accepted", turnId, kind}`（新版でサーバーの `queued` に待機中なら `{status:"accepted", kind:"send", queued:true}`）または `{status:"missing"\|"uncertain"}` | :119 |
| `thread.send` | `{threadId, text, images, messageId?, deferIfBusy?, queue?}` | `{status:"accepted", turnId, kind:"send"}`。新版では `deferIfBusy:true` のとき作業中の拒否を `{status:"busy"}` で返す。`queue:true` で作業中なら保存して `{status:"queued", messageId}` | :121 |
| `thread.steer` | `{threadId, text, images, messageId?}` | `{status:"accepted", turnId, kind:"steer", steered:true}` / `{steered:false}` / `{status:"uncertain", steered?}` | :125 |
| `thread.steerQueued`（新版） | `{threadId, messageId}` | サーバーの `queued` のメッセージを実行中のターンへの割り込みにする。`thread.steer` と同じ応答（待っていなければ `{steered:false}`） | — |
| `thread.retryQueued`（新版） | `{threadId, messageId}` | `{retrying:true}`。`queued[].error` を消して始め直す（待っていなければ `{retrying:false}`） | — |
| `thread.dropQueued`（新版） | `{threadId, messageId}` | `{removed:true\|false}` | — |
| `thread.cancel` | `{threadId}` | `null` | :129 |
| `thread.update` | `{threadId, title?(120 字まで), archived?, pinned?, model?, effort?, permissionMode?, toolMode?}` | `{thread}`。実行中は権限と toolMode を変えられない。プリセットのタスクは制限あり（`threads.js:648-720`） | :131 |
| `thread.remove` | `{threadId}` | `null`。プロジェクトを設定に保存してから消す（`threads.js:751-831`） | :141 |
| `permission.respond` | `{requestId, optionId \| null}` | `null`。`optionId` は `ToolItem.permission.options[]` のもの。`null` は取り消し | :156 |
| `attachment.add` | `{name, mimeType, data(base64)}` | `ImageRef`（`{file, mimeType, name}`）。10MB まで | :158 |
| `skills.list` | `{threadId}` または `{workspace}` | `{skills}` | :44 |
| `skills.overview` | 同上 | `{skills:[{…, descriptionJa?, translatable, improved?}]}`。`improved`（新版）は改善の前に写した状態から変わっていること | :47 |
| `skills.delete` | `{threadId\|workspace, file, target}` | `{deleted}`。同梱スキルは不可。`target` が実体と違えば拒否 | :50 |
| `skills.translate` | `{threadId\|workspace, engine}` | `{translated}`。**課金が発生する**（Claude Code の Haiku か Codex の Luna を利用者が選ぶ） | :61 |
| `skills.usage`（新版） | `{threadId\|workspace}` | `{counts: {名前: 回数}}`。過去30日に全種類のタスクで使われた turn の数（features.md 2.4「スキルと AGENTS.md の改善」）。モデルは使わない | — |
| `skills.audit`・`agentsMd.audit`（新版） | `{}` | `{prompt, count}`。登録プロジェクト横断の監査材料を作成し、報告のみを依頼する文と対象ファイル数を返す。対象がなければ失敗。モデル呼び出し・復元用の写しはなし | — |
| `skills.improve`（新版） | `{threadId\|workspace, file, target}` | `{prompt, count}`。材料を `improve/` に書き、対象を写してから依頼文を返す。タスクは画面が開く。使われていなければ失敗 | — |
| `skills.restore`（新版） | 同上 | `{restored:true}`。最後の改善の前に写した状態へ戻す | — |
| `agentsMd.state`（新版） | `{workspace}` | `{changed}`。写した後に AGENTS.md が変わったか | — |
| `agentsMd.improve`（新版） | `{workspace}` | `{prompt, count}`。そのプロジェクトの会話での利用者の発言を材料にする | — |
| `agentsMd.restore`（新版） | `{workspace}` | `{restored:true}` | — |
| `subagents.list` | `{threadId}`（どの種類のタスク ID でもよい） | `{subagents: SubagentInfo[]}` | :67 |
| `session.data`（新版） | `{kind: "thread"\|"terminal"\|"codex"\|"agy", taskId}` | `{turns, skills: [{name, read, turns: TurnRef[]}], compactions: {count, turns: TurnRef[]} \| null, ptc: {calls, counted, total, max, ops} \| null}`。`TurnRef` は `{n, id}`（1 から数えたターンの番号と、画面のターン ID。分からなければ `id: null`）。`compactions` は AG では `null`。`ptc` は PTC の `js` の呼び出し数（`calls`）と、そのうちエンジンが数えたもの（`counted`）の関数呼び出しの合計・1回の最大・関数ごとの合計（項目の `ops` の和）。数えた呼び出しが無ければ `null`。保存済みの会話がまだ無いタスクは空の結果。features.md 2.4「セッションのデータ」。モデルは使わない | — |

`thread.create` は成功すると設定の `lastWorkspace`、`defaultModel`、`defaultEffort`、`defaultPermissionMode`、`defaultToolMode`（新版で追加）、`workspaces` も更新する（保存の失敗は警告だけで、作成は成功扱い）。モデル・思考レベル・権限モード・`toolMode` は `thread.update` で変えたときも保存し、送信欄の PTC は新規タスクの画面で切り替えた時点で `settings.update` により保存する。指定が無い項目は変えない。

`thread.send` / `steer` / `update` / `remove` / `cancel` は、AB（削除済み）の作業用タスクには `ABは廃止しました` を返す（`index.js:1076-1083`）。新版は AB のタスクを取り込まなければ不要。

### 5.2 ワークスペース・ファイル（`rpc-handlers-workspaces.js`）

| メソッド | 引数 | 戻り値 | 行 |
|---|---|---|---|
| `folder.pick` † | `{}` | `{path \| null}` | :68 |
| `project.create` | `{name, path}` | `{path}` | :72 |
| `project.rename` | `{path, name}` | `{settings}` | :77 |
| `project.color` | `{path, color}` | `{settings}` | :81 |
| `project.hide` | `{path}` | `{settings}` | :89 |
| `workspace.remove` | `{path}` | `{settings}` | :98 |
| `workspace.open` † | `{path, target}` | | :107 |
| `file.stat` | `{refs: string[]（100 件まで）, workspace}` | `{files: {<ref>: {file, line, directory} \| null}}` | :110 |
| `file.open` † | `{ref, workspace, how:"open"\|"reveal"}` | `{file, revealed, …}`。実行できる形式は開かずに場所を表示する | :119 |
| `workspace.git` | `{path}` | `{git}`（ブランチなど） | :127 |
| `system.openUrl` † | `{url}` | | :129 |

† はリモートで拒否。プロジェクトの追加（`:32-50`）は、前後の引用符を除いて絶対パスにし、フォルダがあることを確かめる。`myPc`（プロジェクトなし用フォルダ）はプロジェクトにできない。`workspaces` は先頭に足して 30 件まで。

### 5.3 アカウント・使用量（`rpc-handlers-accounts.js`）

`<provider>` は `anthropic` / `deepseek` / `opencodeGo` / `commandCode`。

| メソッド | 引数 | 戻り値 | 行 |
|---|---|---|---|
| `localLlm.set` | `{baseURL, key}`（旧画面の単一接続） | `{settings, models, forgotKey}` | :20 |
| `localLlm.save` | `{connectionId?, name?, baseURL, key?}`。ID なしは追加。キー省略は維持、空文字は解除。停止中でも登録可 | `{connectionId, modelCount}` | 新版 |
| `localLlm.refresh` | `{}`。起動時・モデル選択や接続設定を開くときに登録先の `/models` を並行取得。応答のない接続先は候補に出さない | `null` | 新版 |
| `localLlm.remove` | `{connectionId?}`（省略時は `main`） | `{settings}` | :33 |
| `account.setKey` | `{provider, key, force?}` | `{check, accounts}` | :42 |
| `commandCode.refresh` | `{}` | `{accounts}` | :76 |
| `account.verify` | `{provider}` | `{check \| null}` | :84 |
| `account.setWorkspace` | `{workspaceId}` | `{check, accounts}` | :97 |
| `account.removeKey` | `{provider}` | `{accounts}` | :115 |
| `chatgpt.login` † | `{method:"browser"\|"device"}` | `{login}` | :126 |
| `chatgpt.cancel` | `{}` | | :144 |
| `chatgpt.logout` † | `{}` | `{accounts}` | :176 |
| `chatgpt.usage` | `{maxAgeMs? = 60000}` | `{usage}` | :145 |
| `codex.login` † | `{method}` | `{codexLogin}` | :130 |
| `codex.cancel` † | `{}` | | :134 |
| `codex.logout` † | `{}` | `{accounts}` | :136 |
| `usage.get` | `{maxAgeMs? = 600000}` | `{usage}` | :150 |
| `usage.setAdminKey` | `{key}` | `{check, usage}` | :155 |
| `usage.removeAdminKey` | `{}` | `{usage}` | :169 |

### 5.4 GP（Codex）タスク（`rpc-handlers-codex.js`）

| メソッド | 引数 | 戻り値 | 行 |
|---|---|---|---|
| `codex.models` | `{}` | `{models: CodexModel[]}` | :23 |
| `codex.task.create` | `{workspace, model?, effort?, permissionMode?, custom?}`（省略値は `settings.codexDefaults`。`custom` は Codex が指揮役の `custom:<id>` で、`model` は指揮役になる） | `{task: CodexTaskSummary}` | :24 |
| `codex.task.get` | `{taskId}` | `{task, turns, permissions: CodexPermission[]}` | :41 |
| `codex.skills` | `{taskId}` | `{skills:[{name, description, path}]}` | :42 |
| `codex.task.send` | `{taskId, text, images}` | `{sent:true}`。実行中なら steer になる | :43 |
| `codex.task.stop` | `{taskId}` | `{task}` | :53 |
| `codex.task.update` | `{taskId, title?, archived?, pinned?, model?, effort?, permissionMode?, custom?}`（`model` だけを送るとカスタムモデルをやめる） | `{task}` | :58 |
| `codex.task.remove` | `{taskId}` | `{removed:true}`。チームのリーダーならチームごと消す | :68 |
| `codex.task.permissions` | `{taskId}` | `{permissions}` | :75 |
| `codex.task.respond` | `{taskId, requestId, decision:"accept"\|"decline"\|"cancel"}` | `{accepted:true}` | :76 |
| `agy.task.create` | `{workspace, model?, mode?, custom?}`（新版のみ。以下 `agy.task.*` も。省略値は `settings.agyDefaults`。`custom` は Antigravity が指揮役の `custom:<id>`） | `{task: AgyTaskSummary}`。指定したモデルが使えない・モードが不正なら断る。指定した値と、`agy.task.update` で変えた値は `agyDefaults` に残る | — |
| `agy.task.get` | `{taskId}` | `{task, turns}` | — |
| `agy.skills` | `{taskId}` | `{skills:[{name, description}]}`。タスクの作業フォルダから呼び出せる Antigravity と Agent Planet のスキル | — |
| `agy.task.send` | `{taskId, text, images}` | `{sent:true}`。先頭の `/名前` が Agent Planet のスキルなら本文を添える。作業中は断る（ACP は 1 度に 1 プロンプト）。AGY の質問は `permission.respond` で答える | — |
| `agy.task.stop` | `{taskId}` | `{task \| null}` | — |
| `agy.task.update` | `{taskId, title?, archived?, pinned?, model?（"" で AGY の既定。送るとカスタムモデルをやめる）, mode?, custom?}` | `{task}`。作業中のモデル・モード変更と、リーダーのモデル・モード変更は断る | — |
| `agy.task.remove` | `{taskId}` | `{removed:true}`。チームのリーダーならチームごと消す | — |
| `codex.task.answer` | `{taskId, requestId, answers:{<questionId>:{answers:string[]}}}`。`answers` が空なら質問を閉じる | `{accepted:true}` | :81 |

### 5.5 端末タスク（CL）（`rpc-handlers-terminals.js`）

`size` は `{cols, rows}`（10–500 × 4–200、既定 100×30）。

| メソッド | 引数 | 戻り値 | 行 |
|---|---|---|---|
| `terminal.create` | `{workspace, size, custom?}`（`custom` は Claude Code が指揮役の `custom:<id>`。省略は前回の選択） | `{terminal: TerminalSummary}` | :10 |
| `terminal.attach` | `{terminalId, size}` | `{snapshot（端末画面の直列化）, terminal, size}`。以後この接続に `termData` などを送る | :20 |
| `terminal.detach` | `{terminalId}` | `null` | :21 |
| `terminal.input` | `{terminalId, data, reply?}` | `null`（`reply` は端末の問い合わせへの自動応答） | :24 |
| `terminal.interrupt` | `{terminalId}` | `null` | :27 |
| `terminal.conversation` | `{terminalId, epoch, since, watch}` | `{epoch, rev, omitted, reset, turns, ids, score?, file}`（差分取得。直近 80 turn） | :31 |
| `terminal.dialog` | `{terminalId}` | `{dialog: null \| {dialogId, questions?, text: string[], options:[{key,label,detail,selected}], screen}}`（承認や質問の画面を読み取ったもの） | :33 |
| `terminal.choose` | `{terminalId, key, label, dialogId}` | `{chosen}` | :34 |
| `terminal.respond` | `{terminalId, dialogId, key?("up"\|"down"\|"left"\|"right"\|"tab"\|"space"\|"enter"\|"escape")}` または `{…, text?（8000 字まで、制御文字不可）}` | `{sent:true}` | :35 |
| `terminal.answer` | `{terminalId, dialogId, answers:{<質問文>: <回答>}, decline}` | `{answered:true}` | :36 |
| `terminal.skills` | `{terminalId}` | `{skills}` | :37 |
| `terminal.send` | `{terminalId, text}` | `{sent:true}`（貼り付けて Enter） | :42 |
| `terminal.resize` | `{terminalId, size, claim}` | `null` | :47 |
| `terminal.insertFile` | `{terminalId, file}`（`attachment.add` の `file`） | `{inserted:true}` | :50 |
| `terminal.restart` | `{terminalId, size}` | `{terminal}` | :57 |
| `terminal.configure` | `{terminalId, model?, effort?, custom?}`（`null` は Claude Code の既定、省略は変えない。`model` だけを送るとカスタムモデルをやめる） | `{terminal}` | :59 |
| `terminal.stop` | `{terminalId}` | `{terminal}` | :60 |
| `terminal.update` | `{terminalId, title?, archived?, pinned?}` | `{terminal}` | :61 |
| `terminal.remove` | `{terminalId}` | `{removed}`。チームのリーダーならチームごと消す | :63 |

### 5.6 チーム（TM）（`rpc-handlers-terminals.js`、実体は `teams.js`）

| メソッド | 引数 | 戻り値 | 行（teams.js） |
|---|---|---|---|
| `team.claudeAuth` | `{workspace, teamId?}` | `ClaudeAuthInspection` | :70（:755） |
| `claude.confirmAuth` | `{workspace, confirmation: ClaudeAuthConfirmation}` | `{confirmed:true}` | :71（:768） |
| `team.create` | `{workspace, size, choices, authConfirmation?}` | `{team, terminal? \| thread? \| codex? \| agy?}`（リーダーの種類による。`agy` は新版のみ）。選んだ構成を `settings.agentTeams` に保存する | :72（:792） |
| `team.update` | `{teamId, patch, authConfirmation?}`。`patch` のうち使うのは `models`、`maxChildren`、`toolMode`、`retiredProviders` | `{team}` | :84（:1661） |
| `team.changeLeader` | `{teamId, model, effort, authConfirmation?}`。Codex のリーダーは不可。`model` は `agy:<id>` も可（推論レベルは ID に含むので `effort` は使わない） | `{team}` | :85（:1707） |
| `team.approve` | `{teamId, approvalId, allow}` | `{team}` | :88（:1488） |
| `team.dismissAsk` | `{teamId, askId}` | `{team}` | :89（:1496） |
| `team.deliver` | `{teamId}`（届かなかった報告の再送） | `{team}` | :90（:1748） |
| `team.childTurns` | `{taskId}` | `{turns}`（Claude の子の会話） | :92 |
| `team.message` | `{teamId, childId, text}` | `{team}` | :93（:1515） |
| `team.steerFollowup` | `{teamId, childId, followupId}` | `{team, steered}` | :94（:1543） |
| `team.dropFollowup` | `{teamId, childId, followupId}` | `{team}` | :95（:1556） |
| `team.removeChild` | `{teamId, childId}` | `{removed:true}` | :96（:1572） |
| `team.stopChild` | `{teamId, childId}` | `{team}` | :97（:1609） |
| `team.stopAll` | `{teamId}` | `{team, stopped: 件数}` | :98（:1621） |
| `team.observerTurns` / `team.observerMessage` | — | **対象外**（観測者） | :86-87 |

eco（削除済み）のチームは、操作系がすべて `RETIRED_ECO` のエラーになる。新版は取り込まなければ不要。

### 5.7 サイドチャット（`rpc-handlers-side-chat.js`）

`kind` は `thread` / `codex` / `terminal` / `agy`（新版）/ `team`（新版で追加）、`id` はそのタスクの ID（`team` はチームの ID）。

新版では対象のタスクを `taskId` で送る（`{kind, taskId, ...}`）。旧版の `{kind, id}` は、JSON-RPC の要求番号の `id` に上書きされ、旧版の画面からは動かなかったとみられるため。下の表の `id` は旧版の記録。

`terminal`（CL タスク）のサイドチャットは画面なしの Claude Code で動く。新版は、支払い方法が確認されていないと `sideChat.send` を断る（`team.claudeAuth` と `claude.confirmAuth` で確認する。サイドチャット欄に同じ確認欄がある）。旧版は確かめていなかったが、`claude -p` は環境変数の API キーを確認なしで使うため。

`agy` は本編の ACP セッションを複製せず、別の読み取り専用 agy を使う。最初の質問に会話の抜粋、その後は新しい動きを添える。`model` は推論レベルを含んだ agy の ID（`null` は agy の既定）、`effort` は使わない。

`team`（新版で追加）は、チーム全体についての読み取り専用の相談。リーダーの実行方式にかかわらず、このアプリの通常タスク用エージェント（`engine: "rpi"`）の隠れたタスクで動く。最初の質問にはチームの現在の状態（リーダー、各子の担当・状態・最新の報告。上限つき）とリーダーの会話の抜粋、以後はチームの最新状態とリーダーの新しい動きを渡す。子の会話全文は毎回渡さず、必要なときだけ、そのチームの隠れタスクだけに渡す `team_conversation` ツール（`{member: "leader" | 子の ID・一意な名前, turns?}`）で読み取り専用に参照する。相談はリーダーや子の会話・作業に混ぜず、チームを操作するツールは渡さない。チームを削除するとサイドチャットも消える。`sideChat` / `sideChatTurn` の `id` はチームの ID で、`state.watch` の `ids` には閲覧中のタスク ID とあわせてチーム ID も入れる。

新版の `sideChat.send` は、任意の `choice: {model, effort}` でサイドチャットのモデルと推論の深さを選べる。

- その質問から使い、サイドチャット側の会話に保存される。同じ会話が続き、タスクの選択は変わらない。
- 省くと、既存のサイドチャットは今のまま、新しいサイドチャットは対象と同じになる。`team` の新しいサイドチャットは、リーダーが通常タスクならそのモデル・推論レベル、それ以外は新しい通常タスクの既定（`defaultModel` / `defaultEffort`）で始まる。
- 使えない値は断り、何も作らず、何も変えない。
- `thread`、`team`、`codex` は `model` が必須。`effort: null` は、`codex` ではモデルの標準、`thread` と `team` では今の値（新しいサイドチャットは上記の開始値）。`terminal` の `null` は Claude Code の既定。
- 画面は選んだ時点で設定の `sideChatChoices`（新版で追加）にタスクの種類（`thread` / `team` / `codex` / `terminal` / `agy`）ごとに保存し、新しいサイドチャット（最初の質問の前と「新しく始める」の後）はどのタスク・ウィンドウでもその種類の最後の選択で始める（`choice` として送る）。保存が無い種類は対象と同じ。

| メソッド | 引数 | 戻り値 | 行 |
|---|---|---|---|
| `sideChat.get` | `{kind, id}` | `{chat: SideChatSummary \| null, turns}` | :4 |
| `sideChat.send` | `{kind, id, text（20000 字まで）, choice?（新版で追加）}` | `{chat}` | :5 |
| `sideChat.stop` | `{kind, id}` | `{chat}` | :6 |
| `sideChat.reset` | `{kind, id}` | `{reset:true}` | :7 |

### 5.8 プリセット（委託・レビュー）（`index.js`、実体は `task-presets.js`）

`source.kind` は `thread` / `terminal` / `codex` / `agy`（新版）。担当は別セッションで起動し、親の会話からは親が作成したブリーフだけを渡す。新版の独立レビューでは「意見を聞く」「レビューして修正」ともに、親や委託先と同じモデル・推論レベルも選べる。

AG の場合、親とのやり取りは元の ACP セッションで行う。親が「AGY の既定」でも AG のモデルにレビューを頼める。DeepSeek 系の担当は選べない。

| メソッド | 引数 | 戻り値 | 行（index.js） |
|---|---|---|---|
| `preset.inspect` | `{source:{kind, id}}` | `{workspace, title, model}` | :1020 |
| `preset.create` | `{requestId（36 字の UUID）, source, kind:"delegate"\|"review", instruction（8000 字まで）, permissionMode:"workspace-write"\|"danger-full-access", browser, command（4000 字まで）, expectedModel, expectedEffort, authConfirmation?, harness?:"dsh"\|"claude"\|"agy"（新版は `"dsh"` の代わりに `"rpi"`）, reviewMode?:"opinion"\|"fix"}`。`checkIds` は拒否。`requestId` と内容の指紋で冪等（`task-presets.js:168-233`） | `{run: TaskPresetRun}` | :1021 |
| `preset.get` | `{runId}` | `{run（report、brief、parentReport、result を含む）, turns}` | :1022 |
| `preset.evidence` | `{runId, kind:"report"\|"patch"\|"original"\|"check", index?}` | `{text, truncated, file}`（128000 バイトまで） | :1023 |
| `preset.stop`（画面は未使用） | `{runId}` | `{run}` | :1024 |
| `preset.resume`（画面は未使用） | `{runId}` | `{run}` | :1025 |
| `preset.message` | `{runId, text（20000 字まで）}` | `{run}` | :1026 |
| `preset.deliver`（画面は未使用） | `{runId}` | `{sent:true}` | :1027 |

#### 新しいセッションに引き継ぐ（新版）

「開く」から、待機中の通常タスク（Rpi・CL・GP・AGY）を同じ実行方式の新しいタスクに引き継ぐ。委託とは違い、引き継ぎ先の作業は開始しない。

- `handoff.create {source:{kind,id}, choice?:{model,effort}}`：元と同じモデル・推論レベルが初期値。変更できるのは同じ実行方式の候補のみ（AGY はモデル ID に推論レベルを含む）。元のセッションに相談・承認・未決を区別した引き継ぎ文を作らせ、正常な回答を確認できたときだけ同じ作業フォルダー・権限で新規作成し、`{thread}` / `{terminal}` / `{codex}` / `{agy}` を返す。目標や自動続行は移さない。
- 作成中の元タスクは `hello` と `handoffs` 通知の `handoffs`（`kind:id` の配列）に載せる。ダイアログを閉じても作成は続くが、二重起動とビルド再起動後の自動再開はしない。CL は Esc で待機に戻ったときも作成を取り消す。CL のモデルと推論レベルは CLI の実行時の表示名ではなく、元の選択（既定を含む）を継承し、引き継ぎ時の変更は通常の新規タスクの既定値に反映しない。
- 文章作成時だけ Rpi はツールを渡さず、CL は `PreToolUse` で拒否、GP は読み取り専用・承認なし、AGY はアプリに届く権限要求を拒否する。GP の読み取りや AGY が確認なしで実行できる操作まで禁止するものではない。
- 初回の引き継ぎ情報は、GP はターン受理、AGY は応答・権限要求などの受理の証拠、CL は正常な `Stop` を確認したら送信済みとする。確認前に失敗した場合は次の送信で再度添える。
- 一覧には元の ID `handoffFrom` だけを載せ、前後のリンクに使う。`handoff.get {source:{kind,id}}`（引き継ぎ先を指定）で `{from,text}` を取得して展開表示。文面は引き継ぎ先に保存し、最初の送信時に作業依頼ではない参考情報として添える。CL は端末での直接入力も対象にするため `UserPromptSubmit` の `additionalContext` を使う。

### 5.9 設定・全体（`index.js`）

サイドバーの `history.search`（新版）は `{query, offset?}` を取り、AG タスクを含むローカルの保存済み会話から `{results, next_offset, ...}` を最大 20 件返す。モデル向けの履歴 MCP とは別の経路。

| メソッド | 引数 | 戻り値 | 行 |
|---|---|---|---|
| `state.get`（画面は未使用。テストが状態を読み直すのに使う） | `{}` | `AppState` | :1029 |
| `state.ping`（新版。既存 WebSocket の疎通確認） | `{}` | `null` | — |
| `state.watch`（新版。`turn`・`codexTurn`・`agyTurn`・`agentTurn`・`sideChatTurn`・`subagent` 等の詳細通知を閲覧中タスク ID に絞る。チームの画面では、チームのサイドチャットの turn を受け取るためチーム ID も含める。`ids` 省略時は全購読。`subagentItems: false` でサブエージェントの `items` を省く。`saver: true` は省データ（スナップショットを 2 秒に 1 回）。省略時は `true`・`false`） | `{ids?: string[], subagentItems?: boolean, saver?: boolean}` | `null` | — |
| `settings.update` | `{patch}`。検証は `settings.js:141-332`。`customInstructionItems` と `customModels` は、`…Base`（画面が元にした値）が現在値と違えば拒否（別の画面の変更を消さないため）。`modelVisibility` と `providerVisibility` はそれぞれキー単位で併合。新版の `promptPresets` は ID ごとに併合（`{"id": {name, text, workspace, favorite}}`、既存項目の省略フィールドは保持、`"id": null` で削除）。新版の `teamPresets` は名前単位で併合し（`{"名前": {maxChildren, models}}`、`null` で削除）、同じ名前は順番を変えずに上書きする。`teamTags`（☆を付けたタグ）も同様にタグ単位で併合する（`{"タグ": {harness, from?}}`、大文字小文字を区別しない。`from` は名前変更の元） | `{settings}` | :1031 |
| `app.restart` | `{}` | `null` | :1039 |
| `remote.set` † | `{enabled}` | `{remoteAccess}` | :1045 |
| `remote.rotate` † | `{}`（token を作り直し、接続中のスマホを切る） | `{remoteAccess}` | :1059 |
| `remote.recheck` † | `{}` | `{remoteAccess}` | :1064 |
| `remote.allowFirewall` † | `{}` | `{remoteAccess}` | :1069 |

### 5.10 更新・モデル一覧（`rpc-handlers-models.js`）

| メソッド | 引数 | 戻り値 | 行 |
|---|---|---|---|
| `updates.check` | `{}` | `{updates}` | :7 |
| `updates.updateClaude` | `{}` | `{updates}` | :8 |
| `updates.updateAgy`（新版のみ） | `{}` | `{updates}`。`agy update` のあと、agy の版とモデル一覧も読み直す（`agyModels`） | — |
| `updates.installApp` † | `{}` | `{updates}` | :9 |
| `modelUpdate.check` | `{}` | `{modelUpdate, busy}` | :11 |

## 6. HTTP の経路（`http-routes.js`）

共通: Host が許可リストにない → 421。URL が壊れている → 400。全応答に `X-Content-Type-Options: nosniff`、`Referrer-Policy: no-referrer`、`X-Frame-Options: DENY`（`:40-44`）。「ローカル」はリモートの受け口にはない経路。

### 6.1 画面が使うもの

| 経路 | 受け口 | 内容 | 行 |
|---|---|---|---|
| `GET /api/auth?t=` | 両方 | 200 `ok` / 403。`no-store` | :188-190 |
| `GET /attachments/<name>?t=` | 両方 | `<name>` は `^[a-f0-9-]+\.(png\|jpg\|gif\|webp)$` だけ。`private, max-age=86400` | :191-202 |
| `GET /local-image?t=&path=` | 両方 | 絶対パスの画像だけ（`file-refs.js` の `IMAGE_TYPES`）。SVG には `Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; sandbox`。`private, no-cache` | :204-217 |
| WebSocket `/ws?t=` | 両方 | 1 章 | `websocket.js` |
| それ以外 | 両方 | GET/HEAD 以外は 405。`web/dist` を配信。範囲外は 403、パスの decode 失敗は 400。`assets/` は immutable、ほかは `no-cache`。知らないパスは `index.html`（SPA）。未ビルドは 500。MIME は html/js/css/svg/png/ico/woff2/json/webmanifest。新版では 1KB 以上のテキスト系アセットに対し `Accept-Encoding: gzip` で gzip 圧縮（`Content-Encoding: gzip`、`Vary: Accept-Encoding`）を返す | :51-75, :218-219 |

開発時は Vite（5173）が `/ws`、`/attachments`、`/local-image`、`/api/auth` を 47130 へ中継する（`web/vite.config.ts`）。

### 6.2 起動スクリプトと子プロセスが使うもの

| 経路 | 受け口 | 本文 | 応答 | 行 |
|---|---|---|---|---|
| `GET /api/ping` | ローカル・token 不要 | — | `{app:"agent-desk", version, codeStamp, busy, clients, remoteClients}` | :90-96 |
| `POST /api/quit?t=` | ローカル | — | POST 以外・未認証は 403、作業中は 409 `busy`、成功は 200 `bye` のあと終了 | :97-104 |
| `POST /api/terminal-hook` | ローカル | `{id, secret, event}`（256KB まで。超過は 413） | POST 以外は 405、受理 204、拒否 403。Claude Code の hook が呼ぶ | :106-120 |
| `POST /api/terminal-question` | ローカル | `{id, secret, input}`（1MB まで） | 扱わないときは 204。扱うときは利用者の回答まで応答を保留し、200 `{decision}`。切断されたら取り下げる | :122-134 |
| `POST /api/team` | ローカル | `{teamId, secret, tool, args}` | 200 `{ok, text}` / `{ok:false, error}`。権限違反は 403。チーム用 MCP が呼ぶ | :136-148 |
| `POST /api/team-observer` | ローカル | 同上 | **対象外** | :150-162 |
| `POST /api/subagent` | ローカル | `{parent:"<kind>:<id>", token, prompt}` | 認証失敗は 403。200 `application/x-ndjson`。15 秒ごとに空行、最後に 1 行 `{ok, text\|error}`。接続が切れたら子を中止する | :166-186 |

これらは `secret` / `token` をそれぞれ別に持ち、画面の token は使わない。新版で子プロセスとの連携を Rust 内で済ませる場合、6.2 は ping と quit 以外そのまま保つ必要はない（外部の Claude Code から呼ぶ hook と MCP は、いずれかの形で必要）。

### 6.3 ChatGPT ログインの戻り先（`chatgpt-login.js:101-135`）

ブラウザーでの SIWC ログインの間だけ、`127.0.0.1` の空きポートに別の HTTP サーバーを立てる（画面の受け口とは別。ad-server か ad-provider-openai のどちらが持つかは実装で決める）。

- 経路は `GET /auth/callback` だけ（ほかは 404）。応答は `text/plain`、`no-store`。
- `state` が一致する GET だけを受ける。違う要求は 400 で、受け付けの回数を使わない。2 回目は 409。
- `error` があれば 400（拒否）。`code` がない、または発行された `client_id` が期待と違えば 400。

### 6.4 終了の条件（`index.js:1138-1147`）

画面の接続がすべて閉じて 30 秒たつと終了する。`--keep-alive`、リモート有効、作業中（`index.js:187` の `busy`）の場合は終了しない。

## 7. types.ts との対応

| 分類 | 型 | 使う場所 |
|---|---|---|
| 全体 | `AppState`、`Settings`、`Accounts`、`Catalog`、`CatalogModel`、`Effort`、`LoginState`、`Updates`、`UpdateChannel`、`AppRelease`、`ModelUpdate`、`AddedModel`、`CommandCodeSync`、`RemoteAccessState` | hello、設定・更新系 |
| 設定の中身 | `UsageDisplay`、`CustomInstructionItem`、`SubagentRoute`、`RouteParent`、`TeamSettings`、`TeamModelChoice`、`TeamPreset`、`TeamPersonalizeMode`、`TeamProvider`、`TeamTier` | `Settings` |
| 通常タスク | `ThreadSummary`、`ThreadStatus`、`PermissionMode`、`ToolMode`、`Turn`、`TurnItem`（`ToolItem`、`TextItem`、`NoticeItem`、`PlanItem`、`SteerItem`）、`PermissionOption`、`TurnUsage`、`OutputSpeed`、`TurnTiming`（新版、camelCase。`turn.timing`）、`ImageRef`、`Attachment` | `thread.*`、`turn` |
| 端末 | `TerminalSummary` | `terminal.*` |
| GP | `CodexTaskSummary`、`CodexModel`、`CodexPermission`、`CodexQuestion`、`TurnTiming`（新版、camelCase。`codexTurn` の turn の `timing`） | `codex.*` |
| AG（新版のみ） | `AgyTaskSummary`、`AgyMode`、`AgyModel`、`AgyStatus` | `agy.task.*`、hello |
| チーム | `TeamSummary`、`TeamChild`、`TeamChildState`、`ClaudeAuthInspection`、`ClaudeAuthConfirmation` | `team.*` |
| プリセット | `TaskPresetRun`、`TaskPresetKind`、`TaskPresetSource` | `preset.*` |
| サイドチャット・サブエージェント | `SideChatKind`、`SideChatSummary`、`SubagentInfo`、`SubagentStatus` | |
| 使用量 | `UsageState`、`LocalUsage`、`UsageTotals`、`ClaudeCostState`、`ClaudeCostSummary`、`ChatGptUsage`、`ChatGptUsageWindow`、`ClaudeLimits`、`UsageScore`（`shared/usage-score.js`、1 point = $0.002） | |

型と実データの食い違い（コードを正とする）:

- 型には削除済みの `ab` が残っている。新版は送らなくてよい（省略可の項目）。`retiredEco` は廃止したエコモードのチームを表示・削除するために送る。
- `Settings` の型に `favoriteSkills` と `fastModePeriods` がない（保存と hello には入る）。
- 保存する `Turn` には型にない `executedModel`、`user.messageId` がある。
- `TurnUsage` は camelCase（`cacheRead` など）で `requests`、`cost`、`score`、`models` を持つ。`ad-core` の `Usage`（`input/output/cache_read/cache_write/reasoning`）とは形が違うので、ad-server で対応づける。
- 承認（`PermissionOption`、`ToolItem.permission`、`permission.respond`）に当たる型は `ad-core` にまだない。実行を止めて待つ場所は ad-agent の `Hooks::before_tool_call` にある（[features.md](features.md) の 3 章と 5 章）。
