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
| `runner.rs` | GP タスク: 会話、承認、質問、追加指示、停止、モデル付け替えでの停止 |
| `items.rs` / `usage.rs` / `input.rs` | 項目の変換、使用量と料金換算、入力（`$skill`、画像） |
| `store.rs` | `codex-tasks.json` と `codex-tasks/<id>.json`（旧版と同じ形） |
| `images.rs` | `generate_image`（直列。ツールの説明と引数の定義もここ） |

app-server は 2 つ。作業用（GP タスク。`work-state/` は残す）と、アカウント用（サインイン・
利用上限・画像生成。`runtime-state/<uuid>/` は停止時に消し、クライアントへの要求はすべて断る）。

## 守っていること

- 利用者の `~/.codex` は使わない。子プロセスには `CODEX_*`、`OPENAI_*`、`CHATGPT_*` を渡さない。
- モデル・アカウントを黙って替えない。`model/rerouted` で別のモデルになったら中断する。
  会話を始めたアカウントと違えば続けない。
- 標準より速くて高いサービス階層（`priority`）は使わない（毎ターン `default` を指定する）。
- 実行中だったターンは、次の起動で中断扱いにする。送り直さない。
- app-server の標準エラーは読み捨てる（認証情報が混じり得る）。サインインの URL は記録しない。

## 旧版との違い

- タスクを削除すると `codex-tasks/<id>.json` も消す（旧版は残した。画面は「履歴を削除します」と
  言う）。Codex 側の会話は残す。
- 実行していないタスクの会話はメモリに持たず、開くときに読む。
- 起動時は、以前サインインしていた場合（`codex-home/auth.json` がある。中身は読まない）だけ
  Codex を起動して利用上限を読む。
- サインイン待ちの app-server が落ちたら、待ち続けずにエラーにする。
- 移していない: 出力速度の表示、サイドチャット用の会話の複写、サブエージェントの橋渡し、
  チーム（旧版から残ったタスクの印は保存したまま扱う）。

## Codex の版を上げる

1. `package.json` と `install.rs` の `CODEX_VERSION` を同じ版にする。
2. 一時フォルダを `CODEX_HOME` にして、`codex app-server generate-json-schema --experimental
   --out <dir>` を実行し、`schema/` の同じ名前のファイルを置き換える。
3. `cargo test -p ad-codex` を通す（偽の app-server と照合する。送る内容がスキーマに合わなければ
   失敗する）。
4. `cargo test -p ad-codex --test real_codex -- --ignored --nocapture` で、本物の実行ファイルとの
   ハンドシェイク・モデル一覧・スキル一覧を確かめる（ログインしない。モデルへの要求は送らない）。

## テスト

`tests/fake/app-server.mjs`（Node）が台本どおりに応える。ターンの本文の最初の単語で台本を選ぶ。
やり取りはすべて記録し、`schema/` と照合する（スキーマに無い項目名も失敗にする）。
モデルの API もネットワークも使わない。
