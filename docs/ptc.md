# PTC

PTC は、組み込みのファイル・シェルのツールの代わりに、モデルに `js` というツールを渡すモードです（MCP などアプリのほかのツールは並べたまま）。モデルは JavaScript を書き、ファイルの読み書きやコマンドの実行をまとめて1回で行います。プログラムの中で宣言した変数は、次の呼び出しにも残ります。旧版は dsh の PTC を使っていましたが、新版では別の場所で自作したもの（E:\ptc-zero）を組み込みました。切り替えは送信欄の「PTC」で、最初はオフ（`native`）です。最後に選んだ状態は設定（`defaultToolMode`）に保存し、次の新しいタスクにも使います。

## 自作版の実測（E:\ptc-zero の RESULTS.md）

- Luna xhigh・7課題で、旧版（dsh の PTC）と比べて費用は課題ごとの比の幾何平均で 0.93 倍、点数はほぼ同じ。はっきり差が出たのは bugfix（0.70 倍）だけ。
- 「変数が残る」「data 引数」「空白を許す edit」のどれを外しても、費用ははっきり変わらなかった。安さの理由は、短い指示文（約2,000字。dsh は約23,000字）とツールが1つだけの単純さとみている。

## 置いたもの

- `ptc/engine/`: 実行エンジン（Node のプロセス。標準入出力で1行ずつ JSON をやり取りする）。コピー元は ptc-zero の 2ef7ce6。やり取りの決まりは `ptc/engine/PROTOCOL.md`（版 2）。
- `ptc/engine/engine.test.mjs`: Rust 側が守る約束のテスト（`npm run test:ptc`）。モデルもネットワークも使わない。
- `package.json`: `acorn`（エンジンが使う構文解析。MIT）を dependencies に追加。Node は 22.19 以上が要る（`engines` と同じ）。

## 組み込みの形

```
ad-agent ──(ツール js)──> ad-ptc の JsTool ──(stdio, JSON lines)──> エンジン（node ptc/engine/worker.mjs、タスクの権限で ad-sandbox の中）
                              │                                       │ セル内の sh(...)
                              │<────────── {call:"sh", ...} ──────────┘
                              ├──> 昇格の要求があれば Host（ad-server: 承認カード）
                              └──> ad_core::CommandRunner（ad-sandbox）でタスクの権限（承認されたらその1回だけ広い権限）で実行
```

- **エンジンは常に `PTC_ENGINE_SHELL_HOST=1` で起動する。** セルの `sh` はエンジン自身では動かさず、ホストが `CommandRunner` で実行する。権限・タイムアウト・出力の扱いが通常のシェルツールと同じになり、全権限でも同じ経路を通る。
- **エンジン自体もサンドボックスに入れる。** セルは `fs` などで直接ファイルを書けるので、コマンドだけを囲っても足りない。`CommandRunner::spawn`（ad-core）で、コマンドと同じトークン・フォルダーの権限・一時フォルダー・job object のまま、標準入出力をホスト側のパイプにつないで起動する。
- 囲われたプロセスは、子プロセスの出力をパイプで受け取れない（Windows の制限トークンが名前付きパイプを開けないため）。`sh` をホストに回すのはこのためでもある。

## 実装（2026-11-30）

| 段 | 場所 | 内容 |
|---|---|---|
| 1 | `crates/ad-core`（`ProcessRequest`・`SpawnedProcess`・`ProcessControl`・`CommandRunner::spawn`）、`crates/ad-sandbox`（`spawn`） | 長く動くプログラムを権限モードのまま起動する口。既定の実装は断る（テスト用の偽の runner はそのまま）。Unix 側は書いたが未コンパイル |
| 2 | `crates/ad-ptc` | エンジンの起動・終了、`js` ツール（`JsTool`）、`sh` の中継、時間切れ・停止・異常終了、Node の検出（`Locator`）、説明文と指示文 |
| 3 | `crates/ad-server/src/tasks/approval.rs`・`ptc.rs` | `sh(command, {sandbox_permissions, justification})` を通常のシェルツールと同じ規則で確かめ、そのコマンドの項目に承認カードを出す。承認はその1回だけ |
| 4 | `crates/ad-ptc/src/prompt.rs` | ptc-zero の文（付録）をもとに、シェル（PowerShell 7・5.1・bash）、権限モード、昇格できるかで文を変える |
| 5 | `crates/ad-server/src/tasks/run.rs`・`mod.rs`・`model.rs`、`hello.rs` | `toolMode` の保存・変更・報告、ターンのツールと指示文、再開時の通知、停止・削除・終了でのエンジンの終了。hello の `app.ptc` |
| 6 | `web/src/components/PtcToggle.tsx`・`Composer.tsx`・`TurnView.tsx`、`web/src/util.ts` | 送信欄の切り替え、`js` の表示 |

テスト: `npm run test:ptc`（エンジンの約束）、`cargo test -p ad-ptc`（本物のエンジンとサンドボックス。Node が無ければ飛ばす）、`cargo test -p ad-server --test integration ptc::`（偽のモデルが `js` を呼ぶタスク: `sh` の中継と項目、承認カード、停止、再起動後の通知、切り替え）、`cargo test -p ad-sandbox --test windows spawned`。

### 実装で決めたこと（ptc）

- **渡すツール:** `js` が置き換えるのは組み込みのツール（read・write・edit・ls・glob・grep・シェル）だけ。MCP、スキル、goal、サブエージェント、Web 検索、拡張のツールは今までどおり並べる（MCP は決めたとおり。ほかもアプリの機能なので残した）。チームの「子を軽くする」（`leanChildren`）で外れるのはブラウザー・デスクトップ・画像生成の MCP だけで、`js` は残る（2026-12-11 まではこの子も `js` が付かず、黙って組み込みのツールで動いていた）。ローカル LLM で基本のツールを切ったターンには `js` も無い。
- **指示文:** PTC のターンは、通常タスクの基本の指示文の代わりに ptc-zero の文を使う（短さが安さの理由とみているため）。プロジェクトの指示ファイル・スキル一覧・goal・利用者の指示などは今までどおり後ろに足す。ptc-zero の「確認のために止まらない」は、Agent Planet の「壊す・戻せない操作の前は聞く」と両立するよう言い換えた。返事の言語の指定も足した。
- **エンジンの寿命:** タスクごとに1つ、最初の `js` で起動し、ターンをまたいで残る（変数を残すため）。次のときに終わる: タスクの停止（セルが動いていないときも。停止したのに後で何か動き続けないように）、削除、アプリの終了、`native` への切り替え、権限モードか作業フォルダーの変更（次のターンの最初で）。同時に残すのは 8 個まで。超えたら一番長く使っていないものを終える（Node 1 つで約 40 MB のため）。直近 10 分に使ったものは、上限を超えても終えない（2026-12-12、下の「同時に残すエンジンと、grep の文字列パターン」）。
- **時間切れ:** セルは既定 600 秒（ptc-zero と同じ）。呼び出しの `timeout` で 3,600 秒まで延ばせる。利用者の承認を待つ間は数えない。エンジンが起動を知らせるまでは 120 秒待つ（混んだ PC で Node の冷えた起動に約 1 分かかった実測があるため）。
- **変数が消えたことの伝え方:** セルの時間切れ・異常終了はそのセルの結果で伝える。停止・アプリの再起動・権限の変更・数の上限で終えたときは、次のターンの最初の要求で利用者のメッセージの前に `[Agent Desk: the JavaScript REPL behind the js tool was restarted …]` を付ける（アプリの再起動後は、会話に `js` の呼び出しがあれば付ける）。どちらも1回だけ。
- **`sh` の作業フォルダー:** 作業フォルダ限定では、`cwd` は作業フォルダーの中だけ（通常のシェルツールと同じ理由: サンドボックスは作業フォルダーを書き込み可にするので、外を指すと書ける範囲が広がる）。
- **画面:** セルの各コマンドは `js` の項目の下に `sh` の項目（`parentCallId`、旧版の PTC の子呼び出しと同じ形）として出し、承認カードもそこに出す。ターンの「ツール N 回」には数えない。タスクごとの切り替えはチームのタスクとプリセットの担当には出さない（サーバーもプリセット・サイドチャット・チームのタスクの切り替えを断る）。チームはチーム設定の `toolMode` に従う（下の「チーム」）。
- **編集の印（2026-12-07）:** セルが `write`・`edit`・`editLines` でファイルを書き換えたときは、ほかの編集ツールと同じく、`js` の行に「+N −M」を出し、開くとファイルごとの差分を出す。ターンの「N 個のファイルを変更」にも数える。書き換えた後でセルが例外を投げても、書き換えは出す。
  - 流れ: エンジン（`ptc/engine/changes.js`）は、セルがそのファイルに最初に書く前の本文を控える。セルが終わったらディスク上の本文と比べ、差分（unified 形式、前後3行）と行数を返事の `changes` に載せる（PROTOCOL.md）。`ad-ptc` がツール結果の `details.changes` に入れ、`transcript.rs` が項目の `changes` に写す。モデルには渡さない。
  - 全文ではなく差分を送るのは、数千行のファイルでも返事を軽くするため。差分はファイルごとに 400 行・4 万字、セル全体で 10 万字までで切る。行数は切らない。比べる手間は前後の一致部分を除いた残りの Myers で、1,000 手か 0.2 秒を超えたら、残り全体を置き換えとして数える。8MB を超えるファイルは追わない。
  - `sh` や、`fsp.writeFile`・`fs.writeFileSync` 以外（コールバック版の `fs.writeFile`・`appendFile`・ストリーム）での書き換えと、NUL を含むファイル（バイナリ）は追わない。セルが時間切れになったときも出ない。`changes` の無い古い記録は今までどおりに表示する。古い Rust はこの欄を読まないので、エンジンだけ新しくなっても困らない。
- **見直し（2026-11-30、実機の試験から）:**
  - 応答が届かずに呼び出しが時間切れまで固まり、変数が消える不具合が3つあった。直し方は次のとおり。
    - 絵文字の途中で切れた文字列: serde_json が孤立サロゲートのエスケープを受け付けないため。エンジンが U+FFFD に替えて送る。
    - fd 1 への直接の書き込み（`fs.writeSync(1, …)`、`stdio: 'inherit'` の子）: 応答の行が壊れていた。エンジンが各行の前にも改行を付け、ホストはプロトコル以外の行を「[written straight to stdout:]」としてそのセルの結果に出す。
    - `await` されない `sh`: セルが終わると止めていたが、エンジンに返事をしていなかった。後で `await` すると固まる。止めたうえで `[aborted]` を返し、セルの結果に止めた数を書く（承認待ちならカードも閉じる）。説明文には「同じ呼び出しで await する」を足した。
  - 宣言の変換: 初期化式の括弧が落ちて `const x = (1, 2)` が 1 になっていた。`crypto`・`navigator` のような getter の名前への代入は無視されていた（宣言のときに普通のプロパティへ置き換える）。同じセルで関数に代入し直しても、次のセルに残らなかった。エンジン自身は `process` を import するので、セルの `const process = …` で `sh` が壊れない。
  - セルの間に出た出力と、タイマーから投げられた例外は、次のセルの結果の先頭に出す。例外でプロセスを終えない（Node の REPL と同じ。前はプロセスと変数が消えた）。
  - `edit`: 空の oldText はエラーにする（前は空行に一致して書き換えた）。空白だけの oldText では、空白を無視した一致を試さない。空白を無視して行ごとに一致したときに newText が空なら、その行を消す（空行を残さない）。
  - `timeout` の値が大きすぎると、`Duration` への変換でパニックしていた。上限で切ってから変換する。
  - 直していない: ブロックの中の `var`（`if (…) { var a }`、`for (var i …)`）は次のセルに残らない。`const` も再代入できる（名前を残すための変換の結果）。`data` という名前は呼び出しごとに上書きされる（説明文に書いた）。
- **Node の検出:** PATH の `node`（相対パスと Microsoft Store のエイリアスは除く）。`package.json` の `engines`（`^22.19.0 || >=24.0.0`）に合う版だけ。エンジンが使う `acorn` が無ければその理由を出す。見つからない結果は 30 秒覚え、その後は探し直す（起動中に Node を入れた場合のため）。

### 残っていること

- 配布: `scripts/pack-release.mjs` が `ptc/` を含める。acorn は起動時・更新時の `npm ci --omit=dev` で入る（配布 zip を一時フォルダーに展開し、`npm ci` の前は「acorn が無い」、後は使える判定になることを確かめた）。
- 実モデルでの比較（既定を `ptc` にするかの判断）はまだ。Claude・DeepSeek などで試していない。
- `js` の中から MCP のツールを呼ぶ形は未検討（今は並べて渡す）。
- Linux・macOS: ad-sandbox の Unix 側の `spawn` は未コンパイル。

## 決めたこと（2026-11-30、リーダー）

- Node の扱い: PTC だけ Node を必須にする（同梱しない）。GP（同梱 Codex）、ブラウザー操作、デスクトップ操作も npm のパッケージで動くので、普段使いの環境にはもともと Node がある。Node が見つからないときは PTC の切り替えを押せなくし、理由を出す。黙って native に落とさない。
- 既定の `toolMode`: 実モデルで比べるまでは `native`。利用者は切り替えで `ptc` にでき、その選択は次の新しいタスクにも引き継ぐ（`defaultToolMode`）。比べた結果で既定を見直す。
- MCP のツール: 最初は `js` と並べて直接渡す（MCP 側の承認・時間切れ・画像の扱いをそのまま使えるため）。`js` の中から呼べる形は後で検討する。
- タスクを再開したとき: エンジンの変数は消えるので、再開後の最初の要求でモデルにそう伝える。
- チーム（2026-11-30、旧版 `server/teams.js` に合わせた）: チーム設定の `toolMode` を、チーム自身のタスク（通常タスクのリーダー、通常タスクの子、切り替え後の通常タスクのリーダー）が使う。Claude Code・Codex のリーダーと子は自分のツールのまま。開始画面・チームの設定・チームのパネルに切り替えがあり、Node が無いと `ptc` での開始・変更は理由つきで断る。変更はリーダー（通常タスク）が動いている間・報告の配送中・子（通常タスク）が動いているか作成中の間は「実行中はPTCを変更できません」で断り（旧版の `toolModeBusy`）、変更後はチームのタスクの `toolMode` を書き換えて次のターンから使う。タスク側の切り替えは「PTCはチームの設定から変更してください」で断る。新規チームの既定は `native`（旧版は `ptc`）。保存済みの設定・チームにある `ptc` はそのまま読む。

## わかっている制限（ptc-zero の検証から。Windows）

- サンドボックス内では Git Bash が起動しない（新版の ad-sandbox も同じ判断で、Git Bash は全権限だけ）。
- 囲われた Node は、出力をパイプで受け取る子プロセスを起動できない。`node --test` は `NODE_OPTIONS=--test-isolation=none` で動く。jest は `--runInBand` なら動く。
- 作業フォルダ限定では、`npm install`（作業フォルダの外にある npm のキャッシュに書く）が失敗する。昇格で対応する。
- vite のビルド、`tsc`、`git commit` は作業フォルダ限定でも動く。
- PowerShell 7 の Store 版は、サンドボックス内で別のプログラムの出力を受け取れない（ad-sandbox は Store 版を候補から外している）。
- 試したモデルは Luna だけ。Claude・DeepSeek などはまだ。

## 付録: ptc-zero の指示文（作業フォルダ限定、Windows PowerShell 5.1 のとき）

ptc-zero の元の文。組み込んだ文は `crates/ad-ptc/src/prompt.rs`（`unsandboxed` は `sandbox_permissions` と `justification` に替えた）。

ツールの説明（`js`）:

```text
Run JavaScript in a persistent Node.js REPL whose working directory is the task folder.
Top-level await works. Names you declare (const, let, function, class) stay defined for later calls, so keep file contents and results in variables instead of reading them again.
What you get back: everything console.log printed, then the value of the last expression statement. Strings are shown raw, other values with util.inspect. Output over 30000 characters is cut in the middle.
Globals:
- await sh(command, {timeout?: seconds = 300, cwd?}) runs a Windows PowerShell 5.1 command (PowerShell syntax, not bash; git, rg, node and npm work, but a Node program cannot start child processes with piped output: spawn EPERM) and resolves to its combined stdout+stderr; a non-zero exit adds "[exit N]" at the end; it never throws.
- await read(file, fromLine?, lineCount?) returns the file's text (lines from fromLine, 1-based).
- await write(file, text) creates or replaces a file (folders are created).
- await edit(file, oldText, newText, {all?}) replaces exactly one occurrence of oldText (or every one with all: true); it throws if oldText is missing or ambiguous.
- data: the optional data argument of this call, as parsed JSON (undefined when not given; replaced on every call).
- fs, fsp (fs/promises), path, require, and every Node.js global.
Several independent steps belong in one call (Promise.all for parallel work). A thrown error ends the call; the variables set before it stay. Start other processes only through sh. When the sandbox blocks a command the task needs (npm install writes a cache outside the folder; jest starts workers), run it with sh(command, {unsandboxed: 'why'}): the user is asked to approve that one command.
```

指示文:

```text
You are a coding agent working on the user's machine (Windows, Node.js 24, Windows PowerShell 5.1, ripgrep as rg). Work only inside the task folder; writes outside it are blocked.

You act through one tool, js, a persistent JavaScript REPL. Each call costs a full round trip, while work inside a call is cheap, so put everything a decision can depend on into one call: read every file you will need together, apply all the edits a step needs together, and run the tests in the same call as the edits when you already know what to change. Keep what you learn in variables and print only what you need to read; to inspect large data, compute summaries in code rather than printing it.

Put file contents and edit texts in the data argument rather than in JavaScript literals, e.g. code "await write('src/a.js', data.a); await edit('src/b.js', data.old, data.new)" with data {"a": "...", "old": "...", "new": "..."}: inside code, a template literal breaks on backticks and ${, and a quoted string needs every backslash doubled. When a call fails, fix only the failing step; the variables from earlier calls are still there. Prefer edit for local changes and write for new files or full rewrites.

Finish the whole task the user asked for before you answer: implement, run the relevant tests or checks, fix what fails. Do not stop to ask for confirmation. Your final answer is a short plain-text summary of what you did and how you verified it.
```

## 探す・行番号で直す道具（2026-12-07）

- 経緯: ローカルの Qwen4-35B-A3B（Strata、xhigh）に PTC で新カードベンチを解かせた。25分・190回の呼び出しのうち、139回はファイルを自前の `fs.readFile` で読み、文字位置で切り出して表示していた。ファイルの一覧は PowerShell の表で見ていた。13回は記憶で書いた oldText が見つからず、`edit` に失敗した。並列実行（`Promise.all`）は0回。PTC は組み込みの grep・glob も外すので、探す手段が `sh` か手書きのコードしかなかった。
- 足したもの（`ptc/engine/files.js`。説明文は `prompt.rs`）:
  - `find(glob?, {path?, all?, max?})`: 作業フォルダーからの相対パスの配列。node_modules・.git・dist・build・coverage・.cache と、ジャンクション・シンボリックリンクはたどらない（`all: true` で前者も含める）。スラッシュの無いパターンは、rg -g と同じくファイル名に当てる。
  - `grep(pattern, {path?, glob?, ignoreCase?, context?, max?})`: `{file, line, text}` の配列。表示は `file:line: text` で、件数と、max を超えた数を末尾に出す。4MB を超えるファイルと NUL を含むファイルは飛ばす。
  - `view(file, fromLine?, lineCount?)`: 行番号付きの本文。`read` は加工しない本文のまま（コードで JSON.parse などに使うため）。
  - `editLines(file, fromLine, toLine, newText)`: 行番号で置き換える。`toLine = fromLine - 1` で前に挿入する。範囲外は投げる。CRLF は保つ。
- 方針: 手順は指示しない。説明文は何ができるかだけを書き、使い方はモデルに任せる。結果は配列なので、セルの中で絞り込みや集計にも使える。
- 追加（同日、Q6・Q7 の観察から）:
  - 説明文に書いただけでは使われなかった（Q6: 8分で PowerShell の検索・表示 37回、新しい道具 0回）。`sh` で再帰の一覧・Select-String・Get-Content などを実行したとき、その出力の末尾に道具の一言を添える（エンジン1つにつき3回まで）。Q7 では PowerShell 0回、`grep`・`find` 31回に変わった。
  - `find` は既定 150 件、`grep` は既定 100 件まで返す。超えた分は、フォルダー別またはファイル別の件数を末尾に出す。モデルが自分で `join` しても付く。`grep` の一致は文字列にすると `file:line: text` になる。`find('*')` が作業コピー全体を並べて3万字を出したため。
  - 変わっていないファイルを丸ごと読み直したときは、そのセルの出力の末尾に「N 回前に読んでから変わっていない」と書く。拒まない。行範囲の読み込みは数えない。Q7 では12分で同じファイルを3〜4回、1回1〜1.8万字読み直していた。
  - `grep`・`find` は 20 秒（`PTC_ENGINE_SEARCH_MS`）または 5 万ファイルで探すのをやめ、それまでの結果に「どこが大きすぎたか、path か glob で絞れる」を添えて返す。モデル・画像・圧縮ファイルなどの拡張子は中身を読まない。Q8 が場所を指定せずに `grep` を呼び、チームのフォルダー（凍結した作業コピーやモデルファイルを含む）を 600 秒たどってセルが時間切れになり、変数がすべて消えたため。
- 独立レビュー（Gemini 4 Neon、同日）の指摘を受けて直したこと:
  - 件数の上限や、探すのを途中でやめたことは、返す配列には入れない。呼び出しの出力の末尾に `[note: ...]` として出す。以前は `join` を上書きしていたが、`sh('eslint ' + files.join(' '))` やファイルへの書き出しに注記が混ざっていた。`sh` の一言も同じように、戻り値ではなく出力の側に出す。
  - フォルダーを幅優先でたどり、`target`・`.venv`・`__pycache__`・`.next`・`.turbo` も飛ばす。予算は項目1つごとに確かめる。`grep` はたどりながら探す。以前は深さ優先で `target/` の中だけで予算を使い切り、`find('*.tsx')` が 0 件で止まっていた。止まったときは、どのフォルダーの中で、時間と件数のどちらで止まったかを書く。
  - 書き方の幅を広げた。`find('*.js', 'src')`・`grep('x', 'src')` のように場所を2番目の引数に文字列で渡す書き方、RegExp の glob、`\` 区切りの glob、`{}` の中の `?` と `**`、`find('src')`（フォルダー名だけを渡すとその中を並べ、一言添える）。小さいモデルがよく書く形が黙って 0 件や全件にならないようにするため。
  - `grep` は、読めないファイルがあっても飛ばして続ける。名前を指定したファイルは拡張子にかかわらず読む。`.lock` は飛ばす対象から外した。
  - 読み直しの判定に `view(file)` と `read(file, 1)` も含める。Windows ではパスの大文字・小文字を区別しない。
  - `view` と `editLines` は、末尾の改行を空の行として数えない。範囲の外を指定したときは、ファイルの行数を返す。
- 説明文に、まとめ方の見本を1つ加えた（`Promise.all` で `grep` と2つの `view` を1回の呼び出しで行う）。小さいモデルは、文で「まとめる」と書いても1回に1つの操作のままだった（Q9 は10分間で1回あたり1.2個。同じファイルの3か所を3回に分けて読んでいた）。命令ではなく見本として置く。あわせて、`find`・`grep` の返す件数の上限と `.total` を説明文に書いた。
- 説明文を整理した（説明文 2,295→2,022字、指示 1,624→1,444字）。道具は使う順に並べた（find・grep・view/editLines が先、read・write・edit が後）。説明文と指示に二重に書いていた「変数に残す」を一か所にまとめた。作業フォルダーの中は相対パスで書ける、と両方に書いた。qwen4 は呼び出しの9割で `E:\作業場\...` という絶対パスを書いていた。そのぶん長くなり、`場` を `场` と打ち間違えて ENOENT にもなっていた。data 引数の説明も短くした（qwen4 は6回の受験でほぼ使っていない）。
- 指示から「判断に要るものは全部1回に入れる・編集をまとめる・テストも同じ呼び出しで」を外した。今は「分かっている手順は1回にまとめてよい（複数の読み込み、編集とそれを確かめるテスト）。まだ見ていないものに依存する手順は次の呼び出しで」と書く。これは ptc-zero が大きいモデル向けに書いた言い方だった。qwen4 は呼び出し30回目以降、まとめて書く計画を思考の中で練り直し続けた。思考の予算（約6,100トークン）に11回達し、思考は1回平均1,800トークンになった（PTC なしでは190トークン）。59分たっても編集は0回だった（Q11）。
- data 引数の見本（`edit(file, data.old, data.new)`）と「部分の変更は edit、新規や全体の書き直しは write」を元に戻した。`397651f` で「qwen4 はほぼ使っていない」として短くしたが、数え方が誤っていた。Q10 は data を27回使い、編集の多くを `data.old`/`data.new` で行っていた。短くしたあとの Q11・Q12 は、編集を始める前に、思考の中で計画を長く練り直していた。
- 思考の送り返し（2026-12-08）: ローカル LLM の設定に `thinkingReplayChars`（settings.json の `localLlm`、既定は null で全文）を加えた。数値を入れると、過去の思考は末尾のその文字数だけを送る。切り方は各メッセージだけで決まるため、会話が伸びても前の部分は変わらず、サーバーの前方一致キャッシュが効く。
  - 再生実験：Q12 の記録の途中から、次の1回を Strata に送り直した（各3回）。指示文の版（b06b096・f8456b0・2315878）を変えても、思考の長さはほぼ同じだった（約2,500〜3,500トークン）。過去の思考を外すと約250トークン、末尾400字だけにすると約300〜600トークン、直近3回だけ残すと約2,000トークンになった。長い思考の主な原因は、指示文ではなく、自分の過去の長い計画をまねることだった。
  - 実地：中継プロキシで末尾400字に切って受験した Q13 は、思考が平均約150トークン、予算到達0回で、54分で完了した。採点は76点で、PTC なしの Q3 は90点。思考を切ったことによる差か、ぶれかは1回では分からない。Q11・Q12（切らない）は、50〜60分たっても編集が0回だった。
  - 切り口の印をやめた（2026-12-08）。切った末尾は「…」で始めていたが、qwen4 は自分の思考もその形で書くようになった。400字で切った受験（Q13〜Q23）では、思考の30〜95%が「…」で始まる断片だった（全文を送った Q2〜Q12 は0%）。固まった回ほど多い：文脈あふれで止まった Q17 は95%で同じ断片を474回、読み直しで固まった Q23 は93%で267回くり返した。今は印を付けず、末尾の中で文の頭（なければ単語の頭）から送る。同じリクエストの中で前に送ったのと同じ思考は、もう一度は送らない。
  - 0 は「送らない」（2026-12-10）。それまでの 0 は末尾の1文や1語を送っていた。カードミニ v2 の文書課題（Qwen、同じ3つの種）で比べると、送らないときは思考が約6分の1になり、4〜6分で終わった（点 36・34・40/40）。末尾400字では 12〜16分（1回は寄り道で60分の時間切れ）、末尾100字でも 12〜21分で、思考の量は400字のときと変わらなかった。PTC なしは 13〜20分（36/40）。種2では送らない回が2-4の集計を誤った（2枚、正解4枚）。設定 0 で確かめた3回も 3.5〜4.6分（36・28・38）。PTC なしで送らない2回は、思考が減らなかった（20分で時間切れ・13.6分）。ただし打ち切りの時間が条件ごとに違う（20〜60分）ので、「PTC なしでは効かない」はまだ弱い。大きい課題（新カードベンチ v5.7、ca3ed62 以降の同じ版）では、送らないと 56・65・35点（32・32・48分）、400字では 70・85・84点（37・54・70分、84点は70分で打ち切った時点）だった。この版では 400字でも速く（古い版の L3 は 87分）、送らないことで得る時間は少なく、点は下がる。既定は変えず、0 は選べる値として残す。
  - 再生実験（12/10）：過去の思考を「直前の1手だけ」「課題を読んだ直後の計画だけ（73字）」残しても、次の思考は全部送ったときと同じ長さに戻った（7,500〜8,800字。送らないと3,600字）。中間の形では速さは得られない。記録は F:\ptc-lab\night-mini-notes.md。
  - ただし、すでに固まった会話には効かない。Q23 の固まった場面を送り直すと、印を外しても同じ一文を写し、思考を空にすると考えずに同じ「次の55行を読む」を続けた。効くとすれば、まねる形が会話にたまる前。

## 型の宣言と fs への一言（2026-12-08）

OSS の同種の実装との比較（`F:\エージェントテスト\PTC-OSS調査.md`）と、Q24 の記録から直した。

- Q24 で見えたこと（PTC、547回の呼び出し）:
  - 420回は `fsp.readFile` で読み、`split('\n')` と `map((l, i) => (i + 1) + ': ' + l)` で行番号を自分で付けていた。`view` は0回。Q13 も同じ形で、Q14 は `read` が262回だった。最初に選んだ読み方を、そのあとも写し続ける。
  - 書き込みは `fsp.writeFile` が53回、`edit` が2回。CRLF を保つための置き換え関数を毎回自分で書いていた。`edit`・`editLines` が CRLF を保つことは、説明文に書いていなかった。
  - 15回目に `const view = await fsp.readFile(...)` と書き、`view` そのものを文字列で上書きしていた。宣言した名前は次の呼び出しにも残るので、そこから先は `view` が使えなかった。Q14・ほかの試しでも、`view`・`read`・`sh` を上書きしていた。
  - 見つからないパス22件のうち8件は、`作業場` を `作業场` と打ち間違えていた。残りの多くは、ファイルのあるフォルダーを推測で書いていた。
  - 同じ呼び出しのくり返しや、Markdown の囲み付きのコードは0件だったので、それへの対策（調査の候補5・6）は入れていない。
- 変えたこと:
  - 説明文の関数一覧を、TypeScript の宣言で書く。戻り値の形も書く（`grep` は `Match[]`、`view` は出力の例）。結果はそのまま次の関数に渡せる、という性質と、見本を1つ（`grep` の結果を `view` に渡す）加えた。dsh・Codex・Cloudflare も同じ見せ方をしている。戻り値の形を書くと、動くのが3〜4B のモデルで成功率が23〜40点上がったという報告がある（調査の候補1）。説明文は約2,000字から約3,200字になった。
  - 説明文から `fs`・`fsp` の名前を外した。グローバルとしては残している。改行コードについて「read・view・grep は \r\n を \n で返す。write・edit・editLines はファイルの \r\n を保つ」と書いた。
  - セルが使う `fs`・`fsp`（`require('fs')` などで得たものも）は、エンジンが包んだものになった。動きは同じ。
    - ソースファイルを `readFile`・`readFileSync` で読むと、出力の末尾に `view`・`edit`・`editLines` の一言を添える（エンジン1つにつき3回まで。CRLF のファイルならそのことも書く）。`sh` の一言と同じやり方。
    - `writeFile`・`writeFileSync` で、CRLF のファイルに \n だけの行を書いたら、その行数を書く（5回まで）。
    - これらの書き込みも、画面の変更（`changes`）に出る。
  - `write` は、元のファイルが CRLF で、新しい本文が \n だけなら、CRLF で書く。`edit`・`editLines` と同じ。CRLF のファイルとみなすのは、改行の半分以上が CRLF のときだけ（3つとも）。以前の `edit`・`editLines` は CRLF が1つでもあれば CRLF とみなしたので、文字列の中に \r\n がある LF のファイルを、丸ごと CRLF に書き換えていた。
  - セルが関数の名前（`view`・`read`・`sh`・`path` など）を宣言で上書きしたら、呼び出しの終わりに元の関数に戻して、そのことを書く。上書きした値は、その呼び出しの中でだけ使える。`const fs = require('fs')` のように同じものを入れ直したときは何も書かない。
  - ファイルやフォルダーが見つからなかったら（ENOENT、`find`・`grep` の path）、近いパスを「did you mean ...?」で添える。名前の打ち間違いは、同じフォルダーの中で一番近い名前（1〜2文字違いまで）に直す。それでも無ければ、同じ名前のファイルを近くのフォルダーで探す。探すのは、見つかった一番深いフォルダーから2つ上までで、作業フォルダーや package.json・.git のあるフォルダーより上には行かない。
- 独立レビュー（同日）を受けて直したこと:
  - 上書きの注記は、`fs`・`fsp`・`path`・`require` に元のモジュールを入れ直したときだけ省く（`require('path').posix` などは注記する）。戻せない名前（`configurable: false`）は一度だけ伝える。セルの処理が例外で終わっても、返事を送って次のセルに進む（以前は以後のセルがすべて止まった）。
  - CRLF を調べるのは、文字列を書くときで、8MB 以下のファイルだけ（600MB のファイルへの小さな書き込みが 3.5 秒かかっていた）。
  - 「did you mean」は、数字だけが違う名前（v1.md と v2.md）と、プログラムの起動の失敗（spawn の ENOENT）には出さない。作業フォルダーがドライブ直下の1段目にあっても探す。
  - NUL を含むファイル（バイナリ）は変更一覧に出さない。注記の回数は、その呼び出しで新しく加わったときだけ数える。
- エンジン（`ptc/engine`）はソースのフォルダーから読むので、新しく起動したエンジンにはすぐ効く。説明文（`prompt.rs`）の変更は、作り直して再起動してから効く。

## 実験用の環境での比較と、静的な import（2026-12-09）

本番と切り離した実験用の Agent Planet（`F:\ptc-lab`）で、qwen4-35b-a3b に小さな課題（`F:\ptc-probe`）を解かせて比べた。結果の表は `F:\ptc-lab\night-report.md`。

- `npm test | Select-String fail` のように、パイプの後ろで出力を絞る `Select-String`・`findstr` を、ファイルの検索とみなしていた。`find`・`grep`・`view` の一言が、テストを走らせただけで使い切られていた。コマンドの先頭にあるときだけ検索とみなす。
- セルに `import { quote } from './src/orders/checkout.js'` と書く失敗が、40回のうち4回あった（どの条件でも）。セルは script として読むので、毎回 SyntaxError で1回むだになっていた。script として読めず、その理由が import・export のときだけ、module として読み直して、静的な import を `const { ... } = await import('...')` に、宣言の前の `export` を消して実行する。文の改行の数は保つので、エラーの行番号は書いたコードと合う。それ以外の export（`export { a }` など）は、元の SyntaxError のまま。
- PTC のときの指示（同日）: ローカル LLM の設定に `ptcInstructions`（settings.json の `localLlm`、既定は空）を加えた。設定 → ローカル LLM の「PTC」の欄で書ける（パーソナライズとは別。PTC を使わないターンには入らない）。PTC のターンだけ、システムプロンプトの js ツールの説明のすぐ後に入る。システムプロンプトなので要約で消えない。パーソナライズではないので、チームの方針（`personalizeMode: leader`）でパーソナライズを渡さない子にも入る。実験用の環境で「分かっている次の読み取り・編集は1回の js にまとめる」の一文を（カスタム指示として）入れると、6課題の合計が 31.8 分から 22.8 分になった。抜け道を探す課題では1回、調べ方が浅くなった。
- まとめ方の段落（同日）: PTC のベースのシステムプロンプト（全モデル。PTC のターンだけ）の「分かっている手順は1回にまとめられる」を、何をまとめるか（検索で見つかったファイル、同じ変更が要るほかの場所、編集とテスト）を言い切る文に変えた。「まとめるのは呼び出しを減らすためで、確かめを省くためではない。直す前に本当の原因を突き止め、報告された場面を試す」も添えた。Qwen にはこれで足りるなら、`ptcInstructions` は空のままでよい。

## プロファイル（2026-12-12）

説明文と指示文を、モデルに合わせて2通り持てるようにした。今は枠だけで、文はどちらも同じ。

- `toolMode` は `native`・`ptc` のまま。PTC の中で、ターンのプロバイダーから選ぶ（`crates/ad-server/src/tasks/ptc.rs` の `profile`）: ローカル LLM は `Local`、それ以外は `Hosted`。切り替え・保存の形・チームの `toolMode` は変わらない。リーダーと子でモデルが違うチームでも、タスクごとに合う文になる。
- `Local` は今の文（12/07 以降、qwen4 で詰めたもの）。`Hosted` 用の文はまだ無く、`Local` と同じものを返す（`crates/ad-ptc/src/prompt.rs` の `tool_description`・`instructions` の分岐）。書くときの出発点は付録の ptc-zero の文（大きいモデル向け、Luna で実測）で、実モデルで測ってから決める。
- エンジンと関数はプロファイルで変えない。タスクの途中でモデルを替えても変数が残るようにするため。補助の一言の出し方などを変えるときは、起動時の環境変数で渡す。
- 特定のモデルだけ別の文が要ると分かったら、`Profile` に足して `profile` でモデルの ID を見る。
- ローカル LLM の `ptcInstructions` は今までどおり `Local` のターンの後ろに付く。

## 呼び出しの数（2026-12-12）

PTC が1回の `js` にどれだけの操作をまとめたかを、画面で見られるようにした。セルの中の `read`・`view`・`grep`・`edit` などはエンジンが直接実行するので、ホストに届くのは `sh` だけで、子の行にも `sh` しか出ない。保存済みのコードから数えると、モデルが自分で書いた関数（`readMany`・`batch` など）の中身が抜ける。GPT-6.3-Astra の2タスクでは、そのやり方だと1回あたり 1.1〜1.7 個になったが、実際は 7〜9 個程度だった。

- 数えるのはエンジン（`ptc/engine/worker.mjs` の `counted`・`countOp`）。セルが呼んだ `sh`・`read`・`view`・`grep`・`find`・`edit`・`editLines`・`write` と、セルの `fs`・`fsp` の `readFile`・`writeFile`（`fsRead`・`fsWrite`）を、呼んだ時点で名前ごとに数える。失敗した呼び出しも、自作の関数やループの中も数える。fs を含めるのは、`fsp.readFile` でしか読まないモデル（Q24 の qwen4）が0個に見えないようにするため。関数どうしは内部の import で呼び合うので、二重には数えない。
- 返事の `ops`（PROTOCOL.md）に、名前ごとの生の回数を載せる。何も呼ばなかったセルにも `{}` を付ける。`ops` が無いのは、分からない場合（古い記録・時間切れ・異常終了）だけになる。何を「1個」とするかは表示する側で決める。今は全部の名前の合計。プロトコルの版は2のまま（ホストは版が完全に一致しないとエンジンを使わず、エンジンはソースのフォルダーから読むので、版を上げると動いている古いバイナリが PTC を使えなくなる）。
- `ad-ptc` がツール結果の `details.ops` に入れ、`transcript.rs` が項目の `ops` に写す。モデルには渡さない。
- 画面: 2個以上なら `js` の行に `×N` を出し、開くと内訳（`// edit 17 · view 5 · sh 1`）を出す。「開く → セッションのデータ」には `PTC 38回 · 平均 8.7 · 最大 23` を出す（関数ごとの合計と記録の無い回数はマウスを重ねると出る）。平均と最大は数えた呼び出しだけで出し、数えた呼び出しが無いタスクでは行を出さない。古い記録をコードから推測して埋めないのは、定義の違う数が混ざるため。
- 子の行として1つずつ出す形（code mode に近い見た目）は見送った。A1 だけで約330行になり、子の `edit`・`write` が `js` の `changes` と重なって「N 個のファイルを変更」を二重に数え、スキル改善の「失敗したツール」の名前にも入るため。
- 数えないもの: ほかの fs の呼び出し（`readdir`・`stat`・`appendFile` など）、動的な `import('node:fs')`、セルが返った後に始まった呼び出し。変数に残した本文を表示し直すだけのセルは0個になるので、この数は「native なら何回のツール呼び出しになったか」より少なく出る。

## 同時に残すエンジンと、grep の文字列パターン（2026-12-12）

GPT-6.3 Astra・GPT-6 Luna・GPT-6.2 Sol が PTC で動いた記録（Astra 21 タスク 336 回、Luna 104 タスク 2,714 回、Sol 33 タスク 1,041 回）を調べて、2つ直した。

- **作業の途中のエンジンを終えていた。** 同時に残すエンジンは 8 個までで、超えると一番長く使っていないものを終える。9 本以上のタスクが同時に動くと、どれも作業中なので、呼び出しの合間にあるエンジンが終わった。9〜18 本を並べたときだけ起きていて、Astra は 336 回のうち 52 回、Luna は 2,714 回のうち 755 回が再起動の直後の呼び出しだった。前の呼び出しの変数を使った呼び出しは `ReferenceError` で失敗した（Astra 9 回）。PTC のオン・オフを比べた過去の計測にも、この再起動が混ざっている。直近 10 分に使ったエンジンは、上限を超えても終えない（`Limits::keep_recent`）。10 分は1回の応答を待つ時間より長く、放置されたタスクのエンジンは今までどおり上限で終わる。
- **`grep('foo\(')` が正規表現のエラーで失敗していた。** 文字列の中の `\(` は JavaScript が先に `(` にするので、`grep('applyWill\(|getTargets\(')` は `applyWill(|getTargets(` として届き、「Unterminated group」になる。Astra で 10 回、Luna で 49 回あり、同じ呼び出しに入っていたほかの読み取りも失われた。正規表現として読めない文字列は、かっこを普通の文字として探す。それでも読めなければ全体を文字どおりに探す。どちらのときも、そうしたことと書き方（バックスラッシュを2つ重ねるか RegExp で渡す）を注記で伝える。RegExp と、読める文字列は今までどおり。

## Sol での実測（2026-12-12）

PTC を詰める実験を GPT-6.2 Sol（effort medium）で始めた。課題はカード小問ベンチ（`F:\エージェントテスト\カード小問ベンチ` の T1〜T3）。実験場は `F:\ptc-sol`（README あり）で、研究用のブランチ `ptc-hosted`（作業ツリー `F:\Agent-Planet-hosted`）をビルドしたサーバーを、本番と別のポート・別のデータフォルダーで動かす。このブランチには、タスクのフォルダーごとに説明文・指示文・エンジンの環境変数を差し替える仕組み（`AGENT_PLANET_PTC_VARIANTS`）があり、変種を同じ回に並べて走らせられる。main には入れていない。上の2つの修正は入れた状態で測った（再起動は0回）。

1条件は 9 本（3課題 × 3回）。費用は API 換算で、キャッシュが毎回当たったとして計算し直した値（下の「キャッシュ」）。

| 条件 | 本数 | 点 | 費用 | 要求 | 時間 |
|---|---|---|---|---|---|
| PTC（今の文面、上限 3 万字） | 27 | 98.7 | $0.229 | 17.6 回 | 203 秒 |
| PTC なし（通常ツール） | 9 | 97.3 | $0.288 | 23.6 回 | 235 秒 |
| 出力の上限を 6 万字に | 9 | 99.6 | $0.242 | 16.9 回 | 203 秒 |
| 上限 6 万字 + 「1往復は約10秒、8,000 字ぶん」と伝える文面 | 9 | 100 | $0.223 | 13.4 回 | 193 秒 |
| 上限 3 万字 + 「1往復は 8,000 字ぶん」と伝える文面 | 9 | 100 | $0.241 | 16.2 回 | 201 秒 |

- **PTC は Sol でも効いている。** 同じ回に走らせた基準（$0.231、18.4 回、220 秒）と比べると、通常ツールは費用 +25%、要求 +28%、時間 +7%。点は同じかやや下。通常ツールの Sol は1回の応答で平均 2.1 個のツールを並べて呼ぶので、差は Astra（要求が半分）より小さい。
- **今の文面と上限は、Sol では動かしても変わらない。** 基準の3回（$0.216・$0.231・$0.240）のばらつきが ±6% あり、どの変種もその中に入る。上限を 6 万字にすると途中を切られる回数は 9 本で 11〜12 回から 1 回に減るが、読む量が 1 割ほど増えて費用は下がらない（切られたあと、モデルは切れた中ほどだけを読み直していた）。往復の費用を数字で伝える文面は、1回目は要求が 2 割減ったが、文面だけを変えた2回目では再現しなかった。Hosted 用の文面は Local と同じままにする。
- **時間は出力の量で決まる。** PTC の 54 本に当てはめると、時間 ≒ 出力 1 トークンあたり 27 ミリ秒 + 要求 1 回あたり約 1 秒。往復を減らしても、書く量（テスト・編集・コード）が同じなら速くならない。出力のうち推論は 8% で、残りはコードと `data`。
- **キャッシュ。** 続きの要求なのに、前の要求で送った分がキャッシュから読まれないことがある（1,106 回のうち 63 回。2,000 トークン以上足りなかった回）。1回目の 9 本では、これで費用が 17% 増えていた（$0.216 → $0.253）。`prompt_cache_key` はセッションごとに送っているので、サーバー側のぶれとみている。変種の比較には、前の要求が持っていた分をキャッシュの単価、増えた分を通常の単価で数え直した費用を使う（`F:\ptc-sol\stats.mjs` の `ideal`）。
- **小問では往復の費用が小さい。** 小問の費用は、新しく読んだ分 45%、キャッシュの読み直し 25%、出力 30%。アプリでの長い作業（Sol、`js` が 35 回以上の 12 タスク）では、キャッシュの読み直しが 34〜77%（中央は約 5 割）になる。往復を減らす工夫と読む量を減らす工夫は、長い課題（新カードベンチ）で測る必要がある。まだ測っていない。
- 失敗した呼び出しは 1.4〜6.3%。1回にまとめる量が増えるほど、途中の1つ（無いフォルダーへの `grep`、無いファイルの `read`）で残りが失われる回数が増える。

## Luna での実測（2026-12-12）

同じ実験場（`F:\ptc-sol`）で GPT-6 Luna（effort high）を 64 本走らせた。課題は同じカード小問ベンチ。点のばらつきが大きいので、後半は T1（不具合修正）と T2（テスト作成）に本数を寄せた。± は平均の標準誤差。

| 条件 | T1 の点 | T2 の点 | T3 の点 | 要求（T1 / T2 / T3） |
|---|---|---|---|---|
| PTC（今の文面） | 62.2 ±4.0（9 本） | 74.2 ±2.0（6 本） | 38.1（3 本） | 16.6 / 9.8 / 25.7 |
| PTC なし（通常ツール） | 66.0 ±2.7（10 本） | 75.3 ±3.7（6 本） | 23.8（3 本） | 22.6 / 16.8 / 45.3 |
| 「まとめる」段落を外した文面 | 70.0 ±6.0（9 本） | 73.1 ±2.6（6 本） | 23.8（3 本） | 21.0 / 12.5 / 39.0 |
| 「呼び出し先・呼び出し元まで読む」を足した文面 | 66.7（3 本） | 72.0（3 本） | 28.6（3 本） | 17.7 / 10.7 / 26.0 |

- **Luna の点は、PTC の有無でも文面でも変わらない。** どの差も誤差の中に入る。以前の記録では「T1 は PTC のほうが低い」ように見えたが、本数を増やすと 62.2 対 66.0 で、差とは言えない（以前の記録には、エンジンの再起動も混ざっていた）。1回目の 3 本ずつでは「まとめる」段落を外すと T1 が 56.7 → 76.7 に見えたが、6 本ずつ足すと 65.0 対 66.7 だった。3 本ずつの比較では、20 点の差も当てにならない。
- **PTC は Luna でも要求を 3〜4 割減らす。** 費用は T1 で −13%、T2 で −34%、T3 で −66%。時間は T2・T3 で短く、T1 では長い（201 秒対 145 秒。REPL の中で確かめのコードを書くぶん、出力が 3 割多い）。
- **Luna が読む範囲は Sol より狭い。** T1 では、直すファイル（movement.ts）はどの回も全部読んでいたが、隣の selectors.ts を読んだ割合は Luna の PTC で 23〜25%、通常ツールで 28〜38%、Sol で 43〜45%。見落とした不具合はその先にあった。文面で「呼び出し先まで読む」と足しても、点は動かなかった。
- **失敗した呼び出しは 6.4%（803 回のうち 51 回）で、型が偏っている。** 当て推量のパス 21 回（`grep` の `path: 'tests'` や、カード名から作ったファイル名）、関数でないものの呼び出し 11 回（多くは JSON の形の思い違い）、SyntaxError 7 回のうち 6 回は Python の三重引用符（`'''…'''`）で編集前後の文を書いたもの、`data` を付けずに `data.x` を使ったもの 2 回。同じコードで2回続けて失敗した回もあった。

これを受けてエンジンを直した（全モデル共通。計測はまだ）:

- `grep`・`find` の `path` に無い場所を渡しても、例外にしない。そこは探さず、「無い」ことと近い名前を注記で伝えて、呼び出しの残りを続ける。`path: ''` は作業フォルダーとして扱う。`read`・`view` は今までどおり例外（返り値が本文なので、エラーの文を本文として返さない）。
- 三重引用符を含むコードの SyntaxError には、「JavaScript に三重引用符は無い。複数行の文は `data` で渡すか、バッククォートで書く」と添える。
- `data` を付けていない呼び出しで `data.x` が TypeError になったら、「この呼び出しには `data` が無い」と添える。
