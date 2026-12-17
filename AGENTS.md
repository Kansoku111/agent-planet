# Agent Planet

Agent Desk（F:\Agent-Desk-DSH、Node + dsh）を Rust で作り直すリポジトリ。そのアプリが Agent Planet。画面は旧版の `web/`（React + Vite）を流用し、サーバーとエージェント基盤を Rust で書く。エージェント部分は pi（TypeScript 版 pi-mono の agent-core / coding-agent）の設計を参考に自作する。全体計画と担当範囲は `docs/plan.md`。

## 名前

- アプリ名は Agent Planet（旧名 Agent Desk Pi。作業フォルダは `F:\Agent-Planet`）。単に「Agent Desk」と書くと旧版を指す。
- このアプリ自身のエージェント（通常タスク）は Rpi（Rust pi）、識別子は `rpi`。`dsh` は旧版が使っていた DeepSeek Harness だけを指す（出典・ライセンス表記、旧データの読み込み）。保存済みの `dsh` 系の名前は読み込みで `rpi` 系に直す（設定は `crates/ad-config/src/settings/load.rs` の `rename_dsh`、実行中のチームの保存は `team.rs` の `TeamSettings::from_saved`）。
- `[Agent Desk …]` の目印、`agent-desk-*` の MCP サーバー名と画面の保存キー、`agent_desk` の名前空間、`AGENT_DESK_TERMINAL_*` などの環境変数、ChatGPT・Codex の接続で送る識別子（`Agent-Desk-SIWC`、`agent_desk` など）、`Agent Desk checkpoint v2` は、保存済みの会話や接続が壊れるので名前を変えない。サンドボックスの SID の種（`agent-desk-pi sandbox`）も同じ。

## 実装と UI

- 実行方式（Rpi・CL・GP・AG）や横断機能を追加・変更するときは、既存の実行方式と UI の形・対応箇所（設定・情報・スキル・チーム・委託・レビュー・API 換算料金など）を並べて揃える。明示的に対象を絞られた場合と、推論レベルなどモデル固有の選択肢は無理に統一しない（一部の方式だけ抜けて手戻りになるのを防ぐため）。
- タスクやサイドチャットで選ぶ設定（モデル・推論レベル・権限・モードのオン／オフなど）は、新しいチャットやセッションでも前回の選択を引き継ぐように保存する（毎回リセットされて選び直しになるのを防ぐため）。
- 軽量モードや「ツールを絞る」設定でツールを減らすときも、`web_search` は使えるまま残す（調べものまで止まるのを防ぐため）。
- まとまった専用設定を増やすときは、既存の一般タブに詰め込まず専用タブへ集約する（設定画面がごちゃつくのを防ぐため。既存機能に属する項目はそのタブへ収める）。
- 機能や実験用の仕組みを廃止・撤回するときは、画面・設定・型・内部コードまで残骸を残さず取り除く（保存済みデータや接続の互換に必要な読み込み処理と固定識別子だけ残す。使われない分岐が溜まって保守が重くなるのを防ぐため）。

## 開発と検証

- Rust は Cargo ワークスペース（`crates/*`）。コミットの前に `npm run check` で整形・画面の型・clippy（警告も失敗）・テストをまとめて確かめる。担当クレートだけなら `npm run check -- -p <crate>`（ワークスペース全体の build は統合担当だけ）。並行作業中は `-j 4` を付け、`CARGO_TARGET_DIR` を `node scripts/target-slot.mjs <自分の名前>` が出す枠（`target/w1`〜`target/w4`）にして他の担当とビルドを取り合わない（同じ枠の担当どうしは cargo のロックで順番待ちするだけ）。画面を開く確認（`npm run ui:smoke`、`npm run e2e:*`）は別に動かす。
- `npm run check` は最初に `target/` を片づける（`scripts/prune-target.mjs`。このチェックアウトの `target/` 直下で5日ビルドしていない置き場を消し、置き場の合計（`release`・`tmp` を除く）が 40GB を超えたら最終書き込みが古い置き場から上限以下になるまで消し（2時間以内に書き込まれた置き場は使用中とみなして残す）、自分の置き場が 20GB を超えたら知らせる。単独では `npm run prune`）。`target/release` と自分の置き場は消さない。
- ad-server の結合テストは `tests/integration.rs` にまとめた1つのバイナリ（ファイルごとに別だと 1 個 250MB が 27 個できた）。テストファイルを足したらそこにも載せる（載せ忘れはテストが落とす）。プロセス全体の環境変数を変えるテストは `Cargo.toml` で別の `[[test]]` にする（`gp_real_codex`）。1ファイル分は `cargo test -p ad-server --test integration <ファイル名>::`（名前の部分一致なので `tasks::` は `agy_tasks::` も含む）。
- 並行作業中は `crates/ad-core`・ルート `Cargo.toml` の `[workspace.dependencies]`・`Cargo.lock` を自分で変えず統合担当へ伝える（クレート固有の依存は担当クレートの `Cargo.toml` に書いてよい）。コミットは担当範囲のパスだけ行う（`git add <自分のパス>` のあと `git commit -m "..." -- <自分のパス>`。`index.lock` で失敗したら少し待って再実行する）。
- 自動テストはモデルの実 API を呼ばない。127.0.0.1 の偽サーバーや録画した応答で確かめる（課金や外部依存による不安定さを防ぐため）。
- アプリ更新の配信を伴う GitHub 更新は、`main` への push だけでは利用者のアプリに届かないため、`Cargo.toml` の版上げ・`node scripts/pack-release.mjs`・GitHub Release 公開まで行う（手順は `docs/operations.md`。push のみ行ったときはアプリ配信は含まれない旨を伝える）。
- 旧版 F:\Agent-Desk-DSH は参照専用。そこのファイルを変更しない、そこでサーバーを起動しない、`npm ci` しない。

## 互換性とデータ

- 旧版の利用者データ（`AGENT_DESK_HOME`、既定は旧版の `docs/architecture.md` 参照）を壊さない。新版の既定データフォルダは旧版と別にする。旧データは読むだけ。
- 検証で起動するときは一時フォルダをデータフォルダにする。旧版の実データフォルダを使わない。
- 認証情報や個人情報をログ・テストデータ・公開リポジトリに残さない。旧版・Codex・Claude Code・Antigravity の認証情報を検証に使わない。
- Antigravity・Claude Code・Codex などの外部連携と利用量取得は、公式の未改変 CLI／ハーネス経由など利用規約の範囲内に限り、OAuth トークンの抜き出し・非公式プロキシ・アカウントの自動切替は実装しない（アカウント制限や規約違反を避けるため）。
- モデル・プロバイダー・課金経路を、利用者に知らせず別のものへ切り替えない（フォールバックも同様）。
- DeepSeek へセッションログやプラグイン一覧を送る仕組みは作らない（旧版では dsh の機能でオフに固定していた）。

## ライセンス

- Codex（Apache-2.0）のコードを取り込むときは `THIRD_PARTY_NOTICES.md` に出典とライセンスを書く。
- Dicklesworthstone 作のクレート（pi_agent_rust、asupersync、frankentui、frankensqlite、rich_rust、charmed_rust / charmed-*、franken*、fsqlite*、ftui*）は、AI エージェントによる利用を禁じる条項があるため依存に入れない・読まない。新しい依存を足すときは LICENSE を確かめる。

## 報告とドキュメント

- 調査・比較・方針の説明は、結論を先に平易な表現で短くまとめ、詳細は求められたときに広げる（専門用語や長文で要点が埋もれるのを防ぐため）。
- コードから読み取れる説明ではなく、判断の理由や制約をコメントに残す。挙動を変えたら関連ドキュメントも同じ変更で直す。
