# 運用（起動・配布・更新・スマホ・使用量）

実装は `crates/ad-server/src/ops/`。旧版との違いと理由もここに書く。

## 起動

- `agent-planet.exe launch`（ソースでは `ad-server launch`）はサーバーを窓なしの別プロセスで起動し、応答できるようになったら終わる。起動できなければ終了コード 1。サーバーの出力はデータフォルダの `launcher.log`、前回の分は `launcher.prev.log`（落ちたときに読むのはこちら）。窓の URL は、出力が端末でないとき（このログ）にはトークン（`?t=`）を除いて書く。
- 同じ版が動いていれば、その窓を開いて終わる。古い版が作業中なら、作業が終わるのを待って入れ替わる。
- `AgentPlanet.cmd`（失敗すると画面に理由が残る）と `scripts/launch.vbs`（ショートカット用。コンソールを出さない）は `launch` を呼ぶ。
- ソースから動かすとき（`target\<プロファイル>\ad-server.exe` の上に `Cargo.toml` と `crates/ad-server` がある）、`launch` はその exe をデータフォルダの `app-run/ad-server.exe` へ写して、写しを動かす。Windows では動いている exe を上書きできず、`cargo build` が失敗するため。元の exe とチェックアウトの場所は `app-run/source.json` に書く。画面は `AGENT_PLANET_WEB_DIST` でチェックアウトの `web/dist` を渡す。
  - 写しの名前は固定。スマホ用のファイアウォールの規則と Claude Code に渡すフックが本体をパスで指すので、再起動のたびに変わらないようにした。古い版がまだその写しで動いているときだけ `ad-server-<時刻>.exe` に写し、次の `launch` が消す。再起動用の `previous-<時刻>.exe`（下の `app.restart`）も、新しい版が応答できるようになったら消す。使用中で消せないものは残り、次の機会に消える。
  - 規則は本体のパスごとなので、スマホ用の受け口を使っているなら、写しから動くようになった最初の一度だけファイアウォールの許可をやり直すことになる。
- アプリの窓の上の帯は Edge が描くので、画面側からは色を変えられない。アプリのテーマが「ダーク」のときだけ Edge を `--force-dark-mode` で起動して帯を黒くする。この指定は画面から見た OS の配色もダークにするので、「システム」と「ライト」では付けない。窓を開くときに決まるため、テーマを変えたあとはアプリの窓をすべて閉じて開き直すと帯に反映される（開いたままだと、指定付きで起動した窓では「システム」にしても画面がダークのままになる）。
- `scripts/install-shortcut.ps1` はスタートメニューに「Agent Planet」を作る（`-Desktop` でデスクトップにも。`-OutDir <フォルダ>` ならそこだけに作る）。アイコンはインストール先の `icons/` に置く。旧版の「Agent Planet」には触れない。
  - ソースでは `target\release\ad-server.exe` を起動するので、それがなければ作り方を示して止まる。`-Build`（`npm run shortcut` はこれを付けて呼ぶ）なら、足りない `web/dist` と release ビルドを先に作る。cargo の出力先は、`CARGO_TARGET_DIR` があってもチェックアウトの `target\`。
  - 窓とショートカットの AppUserModelID は `MSEdge.127.0.0.1_/.agentplanet.Default`。Edge は `--app` の窓の ID をプロファイルのフォルダ名から作る（計算は `browser.rs` の `app_user_model_id`）。初めはフォルダ名が旧版と同じ `browser-profile`（ID `MSEdge.127.0.0.1_/.browserprole.Default`）で、旧版の窓とタスクバーでまとまっていたので、`agent-planet` に変えた。既存の `browser-profile` は窓を開くときに一度だけ `agent-planet` へ移す（サインインなどを残すため）。窓が開いていて移せないときは、その回は古いフォルダのまま開く。改名前の `agent-desk-pi` も同じように移す。
  - ID を変えたので、以前に作ったショートカットは作り直す（`npm run shortcut`。ピン留めしたものも、このスクリプトが同じ名前なら更新する）。
- 次の処理はアプリ本体（`main.rs`）だけが始める。テストでは動かない: 更新の確認（起動の 15 秒後と 6 時間ごと）、Claude の請求額の読み直し（30 分より古いとき）、スマホ用の受け口（設定がオンのとき）。

## 配布

`node scripts/pack-release.mjs` で `release/AgentPlanet-<版>-windows-x64.zip` を作る（版は `Cargo.toml` の `[workspace.package]`）。`--skip-build`、`--exe <ad-server.exe>`、`--dist <フォルダ>`、`--out <フォルダ>`、`--tag v<版>` がある。ビルドするとき画面は出力先の一時フォルダへ書くので、動いているチェックアウトの `web/dist` は上書きしない。

中身は `AgentPlanet/` の下の `agent-planet.exe`、`web/dist/`、`ptc/`（PTC の実行エンジン。テストは除く。使うパッケージ acorn は `package.json` の dependencies なので、起動時と更新時の `npm ci --omit=dev` で入る）、`scripts/launch.vbs`、`scripts/install-shortcut.ps1`、`AgentPlanet.cmd`、`package.json`、`package-lock.json`、`LICENSE`、`README.md`、`THIRD_PARTY_NOTICES.md`、`THIRD_PARTY_LICENSES.md`（`scripts/third-party-licenses.mjs` が `agent-planet.exe` に組み込まれる Rust クレートと `web/dist/` にまとまる UI パッケージのライセンス一覧を生成する）、`release.json`（名前と版。配布版の目印）。

npm のパッケージ（同梱の Codex と内蔵 MCP サーバー）は入れない。`launch` と更新が `npm ci --omit=dev` で入れる（`package-lock.json` が変わったときだけ。目印は `node_modules/.agent-desk-pi-lock`）。npm がなくてもアプリは起動するが、GP のタスクと一部の内蔵ツールは使えない。

## 更新

### 取得元（既定は `Kansoku111/agent-planet`）

既定では公開リポジトリ `Kansoku111/agent-planet` を確認する（テストでは既定を渡さないので外部に通信しない）。次の順で上書きできる:

- 環境変数 `AGENT_PLANET_UPDATE_REPO=owner/name`（GitHub）
- またはデータフォルダの `update-source.json`: `{"repository": "owner/name", "apiUrl": "https://…"}`（`apiUrl` は省略できる。https か、この PC の `http://127.0.0.1`）

GitHub の releases API の形を読む。下書きとプレリリースは除く。配布版では、名前が `AgentPlanet-<版>-windows-x64.zip` で `digest`（sha256）を持つファイルがあるリリースだけを対象にする。

### 入れ替え

自動で入れ替えられるのは配布 zip から入れたもの（exe の隣に `release.json` がある）だけ。ソースから動かしているときは新しい版を知らせるだけ。

1. zip をダウンロードし、ハッシュと中身（`release.json` の名前と版、本体の有無）を確かめる。作業中のタスクがあれば中止する（ダウンロードの前後で確認）。
2. サーバーは本体のコピー（`app-update/updater-<時刻>.exe`）を `apply-update <plan>` で起動して終了する。plan には窓の token が入るので、読んだらすぐ消す。
3. 置き換える項目（zip の最上位。`node_modules` と `.git` は残す）の古いほうを、インストール先の `.update-previous/` へ**移動**してから新しいファイルを置く。旧版はコピーして削除していたが、まだ終わっていない子プロセスの exe は削除できないので、必ず元に戻せるように移動にした。
4. 必要なら `npm ci`、続けて `launch`。起動できなければ元に戻して元の版を起動し、`app-update/result.json` を通して次の画面に理由を出す。経過は `app-update/update.log`。
5. 次の起動は同じポートと token を引き継ぐ（`app-update/handoff.json`。30 分有効で 1 回だけ）ので、開いている窓はそのまま再接続して読み直す。

`release.json` がないフォルダは置き換えない。データフォルダが置き換える項目の中にあるときも置き換えない。

### その他

- Claude Code の行は `claude --version` と npm の `@anthropic-ai/claude-code` の最新版を比べる（入っていなければ npm に問い合わせない）。「更新」は `claude update` を実行する。
- Antigravity（agy）の行は `agy --version` と、公式インストーラー（`antigravity.google/cli/install.ps1`）が読む配布情報の版を比べる（入っていなければ問い合わせず、インストール手順へのリンクを出す）。`agy update` には確認だけの形がないため。配布情報はサインインなしで読める公開ファイル（`antigravity-cli-auto-updater-….run.app/manifests/<OS_CPU>.json`）。「更新」は `agy update` を実行し、版とモデル一覧を読み直す。失敗したときは出力の最後の行を出す。agy は裏で自分でも更新する。未検出とモデル一覧の取得失敗は区別し、「今すぐ確認」で両方を読み直す。
- 同梱の Codex の行は npm の `@openai/codex` の最新版と比べて知らせるだけで、ボタンはない。アプリは Codex の特定の版に合わせて作るので、版はアプリの更新で変わる（上げ方は `crates/ad-codex/README.md`）。dsh は新版にないので行を出さない。
- どれかに新しい版があると、サイドバーの「設定」に点が付き、「設定」を押すと「情報」が開く。
- `app.restart`（ビルドして再起動）: 旧版はサーバーをソースのまま動かしていたので再起動で変更が入った。同じ体験にするため、ソースから動かしているときは次の順に行う。実行中のタスクは止まり、起動し直したあと自動で続きを送る（下の「止めたタスクの再開」。確認と「ビルドして再起動しています…」の表示は旧版と同じ）。`--dev` では使えない。
  1. `cargo build --release -p ad-server --bin ad-server --target-dir <元の exe の target>`（元の exe が debug などならそのプロファイル。`cargo` は PATH から、テストでは `AGENT_PLANET_CARGO`。30 分で打ち切り）。先に本体なのは、時間がかかり失敗しやすいほうを先にして、動いているサーバーが配る画面を本体のビルドが通ってから変えるため。
  2. 動いている写しを `app-run/previous-<時刻>.exe` に写す。
  3. 画面のビルド（`web/dist` の隣に Vite があるとき）。
  4. 更新と同じ適用プログラムで、終了を待って `<元の exe> launch` を起動する（新しいビルドが `app-run/ad-server.exe` に写されて動く）。同じポートと token を引き継ぐ。
  - どこかのビルドに失敗したら今の版が動き続け、理由（cargo なら最初の `error` の行）がエラーの通知に出る。新しい本体が起動しなかったら `previous-<時刻>.exe` を起動し直し、設定の「情報」に「新しいビルドが起動しなかったので、元の版で動いています」と出る。
  - `launch` を通さず `target\release\ad-server.exe` を直接動かしているときは、動いている exe は上書きも削除もできないが名前は変えられるので、ビルドの前にその exe と、同じ中身のハードリンク `deps\ad-server-<hash>.exe` を `<名前>.running-<時刻>` に変えておく。ビルドに失敗したら名前を戻す。残った `.running-*` は次の再起動で消す。再起動後は `launch` を通した写しで動く。
  - 配布版は本体をビルドしない（画面もビルドしない）。
  - 止めたタスクの再開: 終了する直前に、ターンの途中だった利用者自身のタスク（通常・CL・GP・AG）を `app-update/resume.json` に書き、次の起動がそれぞれに「[Agent Desk] アプリの再起動で作業が中断されたため、自動で再開しました。…」を送る（`ops/update/resume.rs`）。通常タスクではこの文をアプリからの通知として扱う。利用者が指示を足さない限り、このターンでモデルが `/goal` を変更・一時停止・再開することはできない。止まっている CL は Claude Code をこの文で起動し直す。チームの担当とリーダー、プリセットの作業者、サイドチャット、サブエージェントは送らない（動かしている側に任せる）。読むのは再起動か更新の引き継ぎ（`handoff.json`）を受けた起動だけで、どの起動でも一度読んだら消す。落ちたときや普通に閉じたときは再開しない（何が起きたかを先に見てもらうため）。

## スマホから使う（Tailscale）

- 受け口はポート 47161（`--remote-port` か `AGENT_PLANET_REMOTE_PORT`）で、Tailscale のアドレス（100.64.0.0/10）だけで待ち受ける。`AGENT_PLANET_REMOTE_ADDRESSES` で代わりのアドレスを指定できるが、この PC の loopback か tailnet のものだけ。
- token は `remote.json`。「新しいリンクを作る」で作り直すと、つないでいるスマホは切断される。
- PC だけの操作（`ws.rs` の `PC_ONLY`）はスマホから拒否する。サインインのコードとリモートのリンクはスマホに送らない。
- Windows のファイアウォールの規則名は `AgentPlanet-Remote-Tailscale`（旧版の規則には触れない）。改名前の `AgentDeskPi-Remote-Tailscale` は、許可し直すときに消す。
- 通信量を抑える（モバイル回線のため）。旧版は permessage-deflate で圧縮していたが、使っている WebSocket の実装（axum）が対応していないので、アプリの側で次のようにする（詳細は `docs/spec/protocol.md` の 1.3）。
  - 1KB 以上のフレームを gzip で送る。走っている turn は 0.5 秒に 1 回、前に送ったものとの差分だけを送る（サーバーは 60ms ごとに turn 全体を作り直していて、長い turn は 1 回で数 MB になる）。
  - タスクを開き直したときや画面に戻ったときの読み込みは、内容が変わっていなければ中身を送らない（`etag`）。サブエージェントのパネルを閉じている間は、サブエージェントの作業内容を送らない。`/local-image` の画像は `ETag` を付け、変わっていなければ 304 を返す。
  - 設定 → スマホの「省データ」（スマホごとに保存。`localStorage` の `agent-desk-data-saver`）をオンにすると、画像はタップしてから読み込み、走っている turn は 2 秒に 1 回にする。
  - 計測（`tests/ops_remote.rs` の `a_phone_downloads_little_while_it_watches_a_long_turn`）: 約 750KB の turn を 60ms ごとに 50 回作り直す（送り元で計 48MB）あいだに、スマホに届くのは約 330KB。

## 使用量

- Web 検索（`web_search` ツール）は、タスクのモデルに関係なく ChatGPT サブスクで行う（旧版と同じ。Luna があれば Luna、なければ一覧の最初のモデル）。ChatGPT にサインインしていないと、このツールは出ない。検索の要求は使用量の記録とターンの集計に入らない。

- 数えるのは通常のタスク（サブエージェント、サイドチャット、圧縮の要約を含む）と、ほかの種類のタスクから橋渡しされた通常タスクの子。GP と CL は数えない（旧版も dsh のログだけを数えていた）。ほかの実行方式で数えるときは `app.ops.usage.record()` を呼ぶ。
- Claude の利用上限は、Claude Code の出力にある読み取り値を `app.ops.usage.claude_limits_reading()` に渡すと表示される（生の `rate_limit_info` でも、画面の形に直した値でもよい）。画面なし実行（サブエージェントの橋渡し、CL タスクのサイドチャット、チームの Claude の子）の分は渡している。
- Claude の請求額は Admin API キーを入れたときだけ読む。

## データフォルダに書くもの

データフォルダの既定は `%APPDATA%\AgentPlanet`。改名前の `%APPDATA%\AgentDeskPi` があって `AgentPlanet` がないときは、`AgentDeskPi` をそのまま使う。移さないのは、タスクの記録、サンドボックスの権限、Claude Code の会話記録が中の絶対パスにひも付くため（macOS・Linux も同じ扱い）。

| ファイル | 中身 |
|---|---|
| `usage-history.json` | 日ごと・モデルごとの使用量（version 2）。壊れていたら `.corrupt-<時刻>` に退避して知らせる。新しい版が書いたものは書き換えない |
| `claude-cost.json` | Admin API から読んだ日ごとの請求額 |
| `claude-limits.json` | Claude の利用上限の最後の読み取り値 |
| `model-updates.json` | モデル一覧の確認の時刻と、最近増えたモデル |
| `remote.json` | スマホ用の token |
| `update-source.json` | 更新の取得元（利用者が置く） |
| `app-update/` | 更新の作業（ダウンロード、plan、適用プログラム、引き継ぎ、結果、ログ） |
| `launcher.log`, `launcher.prev.log` | `launch` で起動したサーバーの出力 |
| `app-run/` | ソースから動かすときの本体の写しと `source.json`、再起動の前の版の写し |
| `agent-planet/` | アプリの窓（Edge `--app`）のプロファイル。以前は `agent-desk-pi`、その前は `browser-profile` |
