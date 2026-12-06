# Agent Planet

Agent Desk（F:\Agent-Desk-DSH、Node + dsh）を Rust で作り直すリポジトリ。そのアプリが Agent Planet。画面は旧版の `web/`（React + Vite）を流用し、サーバーとエージェント基盤を Rust で書く。エージェント部分は pi（TypeScript 版 pi-mono の agent-core / coding-agent）の設計を参考に自作する。全体計画と担当範囲は `docs/plan.md`。

## 名前

- アプリ名は Agent Planet（旧名 Agent Desk Pi。作業フォルダは `F:\Agent-Planet`）。単に「Agent Desk」と書くと旧版を指す。
- このアプリ自身のエージェント（通常タスク）は Rpi（Rust pi）、識別子は `rpi`。`dsh` は旧版が使っていた DeepSeek Harness だけを指す（出典・ライセンス表記、旧データの読み込み）。保存済みの `dsh` 系の名前は読み込みで `rpi` 系に直す（設定は `crates/ad-config/src/settings/load.rs` の `rename_dsh`、実行中のチームの保存は `team.rs` の `TeamSettings::from_saved`）。
- `[Agent Desk …]` の目印、`agent-desk-*` の MCP サーバー名と画面の保存キー、`agent_desk` の名前空間、`AGENT_DESK_TERMINAL_*` などの環境変数、ChatGPT・Codex の接続で送る識別子（`Agent-Desk-SIWC`、`agent_desk` など）、`Agent Desk checkpoint v2` は、保存済みの会話や接続が壊れるので名前を変えない。サンドボックスの SID の種（`agent-desk-pi sandbox`）も同じ。

## 開発と検証

- Rust は Cargo ワークスペース（`crates/*`）。コミットの前に `npm run check` で整形・画面の型・clippy（警告も失敗）・テストをまとめて確かめる。担当クレートだけなら `npm run check -- -p <crate>`（ワークスペース全体の build は統合担当だけ）。並行作業中は `-j 4` を付け、`CARGO_TARGET_DIR` を `target/<自分の名前>` にして他の担当とビルドを取り合わない。画面を開く確認（`npm run ui:smoke`、`npm run e2e:*`）は別に動かす。
- `npm run check` は最初に `target/` を片づける（`scripts/prune-target.mjs`。このチェックアウトの `target/` 直下で5日ビルドしていない置き場を消し、自分の置き場が 20GB を超えたら知らせる。単独では `npm run prune`）。`target/release` と自分の置き場は消さない。
- ad-server の結合テストは `tests/integration.rs` にまとめた1つのバイナリ（ファイルごとに別だと 1 個 250MB が 27 個できた）。テストファイルを足したらそこにも載せる（載せ忘れはテストが落とす）。プロセス全体の環境変数を変えるテストは `Cargo.toml` で別の `[[test]]` にする（`gp_real_codex`）。1ファイル分は `cargo test -p ad-server --test integration <ファイル名>::`（名前の部分一致なので `tasks::` は `agy_tasks::` も含む）。
- 共通の型とトレイトは `crates/ad-core`。変更が要るときは自分で書き換えず、報告で必要な変更を伝える（統合担当が入れる）。
- ワークスペース共通の依存（ルート `Cargo.toml` の `[workspace.dependencies]`）は統合担当だけが変える。クレート固有の依存は自分のクレートの `Cargo.toml` に直接書いてよい。`Cargo.lock` は統合担当がコミットする。
- コミットは担当範囲のパスだけ: `git add <自分のパス>` のあと `git commit -m "..." -- <自分のパス>`。`index.lock` で失敗したら少し待って再実行する。
- テストはモデルの実 API を呼ばない。127.0.0.1 の偽サーバーや録画した応答で確かめる。
- 旧版 F:\Agent-Desk-DSH は参照専用。そこのファイルを変更しない、そこでサーバーを起動しない、`npm ci` しない。

## 互換性とデータ

- 旧版の利用者データ（`AGENT_DESK_HOME`、既定は旧版の `docs/architecture.md` 参照）を壊さない。新版の既定データフォルダは旧版と別にする。旧データは読むだけ。
- 検証で起動するときは一時フォルダをデータフォルダにする。旧版の実データフォルダを使わない。
- 認証情報や個人情報をログ・テストデータ・リポジトリに残さない。旧版・Codex・Claude Code の認証情報を検証に使わない。
- モデル・プロバイダー・課金経路を、利用者に知らせず別のものへ切り替えない（フォールバックも同様）。
- DeepSeek へセッションログやプラグイン一覧を送る仕組みは作らない（旧版では dsh の機能でオフに固定していた）。

## ライセンス

- Codex（Apache-2.0）のコードを取り込むときは `THIRD_PARTY_NOTICES.md` に出典とライセンスを書く。
- Dicklesworthstone 作のクレート（pi_agent_rust、asupersync、frankentui、frankensqlite、rich_rust、charmed_rust / charmed-*、franken*、fsqlite*、ftui*）は、AI エージェントによる利用を禁じる条項があるため依存に入れない・読まない。新しい依存を足すときは LICENSE を確かめる。

## コメントとドキュメント

- コードから読み取れる説明ではなく、判断の理由や制約をコメントに残す。挙動を変えたら関連ドキュメントも同じ変更で直す。
