# PTC（実装の準備）

PTC は、モデルに `js` というツールを1つだけ渡すモードです。モデルは JavaScript を書き、ファイルの読み書きやコマンドの実行をまとめて1回で行います。プログラムの中で宣言した変数は、次の呼び出しにも残ります。旧版は dsh の PTC を使っていましたが、新版では別の場所で自作したもの（E:\ptc-zero）を組み込みます。

## 自作版の実測（E:\ptc-zero の RESULTS.md）

- Luna xhigh・7課題で、旧版（dsh の PTC）と比べて費用は課題ごとの比の幾何平均で 0.93 倍、点数はほぼ同じ。はっきり差が出たのは bugfix（0.70 倍）だけ。
- 「変数が残る」「data 引数」「空白を許す edit」のどれを外しても、費用ははっきり変わらなかった。安さの理由は、短い指示文（約2,000字。dsh は約23,000字）とツールが1つだけの単純さとみている。

## 置いたもの

- `ptc/engine/`: 実行エンジン（Node のプロセス。標準入出力で1行ずつ JSON をやり取りする）。コピー元は ptc-zero の 2ef7ce6。やり取りの決まりは `ptc/engine/PROTOCOL.md`（版 2）。
- `ptc/engine/engine.test.mjs`: Rust 側が守る約束のテスト（`npm run test:ptc`）。モデルもネットワークも使わない。
- `package.json`: `acorn`（エンジンが使う構文解析。MIT）を dependencies に追加。Node は 22.19 以上が要る（`engines` と同じ）。

## 組み込みの形

```
ad-agent ──(ツール js)──> PTC ツール（Rust、新規）──(stdio, JSON lines)──> エンジン（node ptc/engine/worker.mjs）
                              │                                              │ セル内の sh(...)
                              │<──────────── {call:"sh", ...} ───────────────┘
                              └──> ad_core::CommandRunner（ad-sandbox）でタスクの権限のまま実行
```

- **エンジンは常に `PTC_ENGINE_SHELL_HOST=1` で起動する。** セルの `sh` はエンジン自身では動かさず、ホストが `CommandRunner` で実行する。権限・タイムアウト・出力の扱いが通常のシェルツールと同じになり、全権限でも同じ経路を通る。
- **エンジン自体もサンドボックスに入れる。** セルは `fs` などで直接ファイルを書けるので、コマンドだけを囲っても足りない。読み取り専用・作業フォルダ限定は、タスクの権限と同じにする。
- 囲われたプロセスは、子プロセスの出力をパイプで受け取れない（Windows の制限トークンが名前付きパイプを開けないため）。`sh` をホストに回すのはこのためでもある。

## 実装の段取り

1. **ad-sandbox: 長く動くプロセスを囲って起動する。** 今の `run` は1回で終わるコマンド用。エンジン用に、標準入力・出力をホスト側のパイプにつないだまま、job object・権限・一時フォルダは `run` と同じ扱いで起動し、止めるときは子孫ごと終了できる口が要る。`CommandRunner` に足すなら ad-core の変更（統合担当へ依頼）。
2. **PTC ツール（Rust）。** 置き場所は新しいクレート（例: `crates/ad-ptc`）を想定。
   - タスクごとにエンジンを1つ、最初の呼び出しで起動する。
   - セルの時間切れ（既定 600 秒）やエンジンの異常終了では起動し直し、「変数が消えた」とモデルに伝える。
   - タスクの停止・削除ではエンジンを終了する。
   - 出力は 30,000 字を超えると中央を切る（エンジン側で実施）。
   - `sh` の要求は `ToolContext` の `runner` と `mode` で実行し、結果を `{callId, output}` で返す。終了コードが 0 以外なら `[exit N]` を付ける。
3. **権限の昇格。** 新版には dsh と同じ承認の仕組みがある（`crates/ad-server/src/tasks/approval.rs`: `sandbox_permissions` と `justification`、承認はその1回だけ）。エンジンの `sh(command, {unsandboxed: 理由})` は、ptc-zero で付けた仮の形。組み込むときは `{sandbox_permissions, justification}` に揃え、ホストからこの承認カードにつなぐ。セルの `write` や `fs` には昇格がないので、作業フォルダの外に書くには昇格つきの `sh` を使う。
4. **指示文。** ツールの説明は `ShellInfo` から作る（PowerShell 7・Windows PowerShell 5.1・bash で文が違う）。ptc-zero の文を末尾に載せた。
5. **ad-server。**
   - `toolMode: "ptc"` のタスクは、組み込みツールの代わりに `js` を渡す。
   - `ThreadSummary.toolMode` は実際のモードを返す（今は常に `native`）。
   - サイドチャットは今のまま `native`。
   - MCP のツールは `js` と並べて直接渡すか、`js` の中から呼べるようにするかを決める（dsh はすべてのツールを `js` の中から呼ぶ形、ptc-zero は MCP なし）。
6. **画面。** PTC の切り替え（旧版の `components/PtcToggle.tsx`）を出す。`js` の呼び出しをコードと出力として表示する。

## 決めたこと（2026-11-30、リーダー）

- Node の扱い: PTC だけ Node を必須にする（同梱しない）。GP（同梱 Codex）、ブラウザー操作、デスクトップ操作も npm のパッケージで動くので、普段使いの環境にはもともと Node がある。Node が見つからないときは PTC の切り替えを押せなくし、理由を出す。黙って native に落とさない。
- 既定の `toolMode`: 実モデルで比べるまでは `native`。利用者は切り替えで `ptc` にできる。比べた結果で既定を見直す。
- MCP のツール: 最初は `js` と並べて直接渡す（MCP 側の承認・時間切れ・画像の扱いをそのまま使えるため）。`js` の中から呼べる形は後で検討する。
- タスクを再開したとき: エンジンの変数は消えるので、再開後の最初の要求でモデルにそう伝える。

## わかっている制限（ptc-zero の検証から。Windows）

- サンドボックス内では Git Bash が起動しない（新版の ad-sandbox も同じ判断で、Git Bash は全権限だけ）。
- 囲われた Node は、出力をパイプで受け取る子プロセスを起動できない。`node --test` は `NODE_OPTIONS=--test-isolation=none` で動く。jest は `--runInBand` なら動く。
- 作業フォルダ限定では、`npm install`（作業フォルダの外にある npm のキャッシュに書く）が失敗する。昇格で対応する。
- vite のビルド、`tsc`、`git commit` は作業フォルダ限定でも動く。
- PowerShell 7 の Store 版は、サンドボックス内で別のプログラムの出力を受け取れない（ad-sandbox は Store 版を候補から外している）。
- 試したモデルは Luna だけ。Claude・DeepSeek などはまだ。

## 付録: ptc-zero の指示文（作業フォルダ限定、Windows PowerShell 5.1 のとき）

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
