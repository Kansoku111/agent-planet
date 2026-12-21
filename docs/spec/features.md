# 機能の一覧と移す順番（旧版の書き出し）

- 出典: 旧版 `F:\Agent-Desk-DSH`（コミット `6a1613b`）。プロトコルは [protocol.md](protocol.md)、データは [data-formats.md](data-formats.md)。
- 行数は git 管理下のファイルを `wc -l` で数えた値（コメント・空行込み）。複数の機能が同居するファイル（`index.js`、`teams.js`、`threads.js`、`terminals.js` など）は主な分類に入れた。
- 「規模」は新版で移す手間の見立て（旧版の行数と、外部への依存・不確かさからの判断。測った値ではない）。S: 小、M: 中、L: 大、XL: 非常に大きい。

## 0. 全体の大きさ

| 対象 | 量 |
|---|---|
| `server/`（`.js` と `.ps1`） | 192 ファイル、29,355 行 |
| `shared/*.js` | 148 行 |
| `web/src` | TS/TSX 13,887 行、CSS 5,505 行（新版へコピーして流用） |
| `test/` | 278 ファイル、42,724 行（挙動の細部はテストが仕様になっている所が多い） |

画面の主な状態管理は `web/src/store.ts`、型は `types.ts`。画面は流用するので、下の「画面」は動作確認の場所を示す。

## 1. 対象外・削除済み（移さない）

| 項目 | 旧版に残るもの | 新版での扱い |
|---|---|---|
| **PTC**（`docs/ptc.md`） | `ptc*.js` 13 ファイル 531 行、`components/PtcToggle.tsx` | 旧版の dsh 版は移さず、自作版（`ptc/engine`、`crates/ad-ptc`）を組み込んだ。切り替えは送信欄の PtcToggle。既定は `native` |
| **TM の観測者**（対象外） | `team-observer-*.js` 4 ファイル 293 行と `teams.js` 内の observer 部分、`components/ObserverChat.tsx`、RPC `team.observer*`、`/api/team-observer`、設定 `observerModel` | 作らない。画面の観測者の欄は隠す |
| Plan（削除済み） | 古い turn の `plan` 項目、`plan` 引数の拒否 | 過去の会話の表示だけ |
| eco（削除済み） | `execution` を持つチーム（閲覧と削除だけ） | 取り込まない |
| チャット＋Web 検索（削除済み） | 権限 `chat-web` の読み替え | 取り込みで `read-only` にする |
| 高速モード（削除済み） | `fast-mode.js`（過去の料金計算）、`fast-mode-hook.js`（**名前は昔のもの**。いまは SIWC の差し込みと、下の 3 章のサーバー側フォールバックの除去） | 高速モードは作らない |
| AB（削除済み） | `ab` を持つタスク（非表示） | 取り込まない |
| ターン単位の取り消し（削除済み） | なし。ただし `checkpoints.js` は**プリセットの差分作成で現役** | 取り消し機能は作らない |
| dsh の `workflow` ツール、dsh の更新の仕組み | `tool-workflow` は無効、`dsh-compatibility.js`、`scripts/check-dsh.mjs` | 不要 |
| DeepSeek へのセッションログ・プラグイン一覧の送信 | 旧版は dsh の機能を毎起動オフにしている | **仕組み自体を作らない** |

## 2. 機能一覧

見出しや機能名のかっこ内の「約 n 行」は分類の合計、ファイル名の直後のかっこ内はそのファイルの行数（どちらも `server/` が基準。更新・インストールだけは `scripts/` を含む）。**分類ごとの全ファイルと行数は末尾の付録。**

2.2 の通常タスクが依存する外部は、dsh と `@agentclientprotocol/sdk`（ACP）。中身は 3 章。

### 2.1 サーバー基盤（約 2,800 行、規模 M）

| 機能 | 内容 | 旧版 | 画面 | 外部 |
|---|---|---|---|---|
| 受け口と認証 | token、Host/Origin の検査、HTTP、WebSocket、hello、終了条件 | `index.js`(1238)、`http-routes.js`(257)、`websocket.js`(117) | 全体 | — |
| 保存 | 原子的な書き込み、壊れたファイルの退避、データフォルダの排他 | `json-file.js`、`data-lock.js`、`paths.js` | — | — |
| 起動の一本化・引き継ぎ | 同じ data を使う旧サーバーの検出と引き継ぎ、`/api/ping` のコード指紋 | `single-instance.js`、`code-stamp.js` | — | — |
| 設定 | 既定値、移行、検証、同時編集の衝突防止 | `settings.js`(452) | 設定の各タブ | — |
| プロジェクト | 追加・名前・色・非表示、My PC、git の状態 | `rpc-handlers-workspaces.js`、`project-colors.js` | `Sidebar`、`ProjectDialog`、`Pickers` | git |
| ファイルと OS 連携（約 700 行） | 回答内のパスの解決、開く・場所を表示、フォルダ選択、ターミナルで開く、アプリの窓 | `file-refs.js`、`system.js`、`*.ps1` | `FileRef`、`ThreadView` の「開く」 | PowerShell、Explorer、ブラウザー |
| 子プロセスの後始末・メモリの記録 | タイムアウト時にツリーごと終了 | `process-tree.js`、`memory-watch.js` | — | — |

### 2.2 通常タスク（約 2,300 行 ＋ 3 章のエージェント基盤、規模 L）

| 機能 | 内容 | 旧版 | 画面 |
|---|---|---|---|
| 作成・送信・停止・再開 | 作成の冪等性、送信の受領記録、初回の題名（最初の依頼から 48 字） | `threads.js`(1571)、`thread-utils.js`、`rpc-handlers-threads.js` | `Home`、`ThreadView`、`Composer`、`outbox.ts` |
| 会話の記録と配信 | turn と項目への畳み込み、60ms にまとめた配信、`.live.json`、使わない会話をメモリから外す（10 分・4 件） | `transcript.js`、`transcript-writer.js` | `TurnView`、`Markdown` |
| 割り込み（steer）と予約送信 | 実行中の追加指示、結果不明の扱い。新版（Rpi）は作業中の予約送信をサーバーがタスクに保存し（`ThreadSummary.queued`）、ターンが終わると（失敗時も）自動で次のターンにするので、ウィンドウを閉じていても続く（protocol.md §2.5） | `threads.js:1241-1332` | `Composer` |
| 承認 | ツールの承認カード | `threads.js:1475` | `TurnView` |
| タスクの操作 | 名前、ピン、アーカイブ、削除、複数選択の削除（チームのリーダーを含むと子タスクと報告も消えることを確認で示す） | `threads.js` | `Sidebar` |
| 添付と画像 | 10MB まで、画像はモデルへ、ほかはパスを渡す | `attachments.js`、`image-attachments.js` | `Composer` |
| 権限モードの切り替え | 旧版は新しいセッションにして要約（24000 字まで）を引き継ぐ。新版は同じ会話で切り替えられるなら引き継ぎは不要 | `runtime.js`(339)、`threads.js` | 権限の選択欄（マウスホイールでは変えない） |
| 出力速度（約 330 行、フックを含む） | `≈ t/s` の表示。受信中は推定、完了時は課金トークンから（`basis:"usage"`） | `output-speed*.js`、`codex-output-speed.js` | `TurnView` |
| 時間の内訳（新版） | Rpi と CL（画面なし）・AG（stream-json・ACP）・GP（Codex）のターンごとに、測れる項目だけ応答待ち・生成・ツール・再試行をミリ秒で測って保存し、折りたたみを開いたときに短い 1 行で出す（data-formats.md の `TurnTiming`）。CL の画面あり（TUI）は出さない。デルタごとには測らず、区切りだけで測る | | `TurnView` |
| 通知 | 完了・承認待ちのデスクトップ通知 | `index.js`、`web/src/notification.ts` | 設定 → 一般 |

### 2.3 モデル・アカウント・使用量

| 機能 | 内容 | 旧版（行） | 画面 | 外部 | 規模 |
|---|---|---|---|---|---|
| プロバイダーと認証（約 2,400） | ChatGPT サブスク（公式 SIWC の登録とログイン、WebSocket/HTTP）、Anthropic・DeepSeek・OpenCode Go・Command Code の API キー、ローカル LLM、キーの確認、資格情報の保存、Web 検索（SIWC の hosted `web_search`） | `siwc-*.js`、`chatgpt-login.js`、`credentials.js`、`key-check.js`、`local-llm.js`、`command-code.js`、`web-search*.js`、`responses-events.js`、`gpt-cache-diagnostics.js`、`thinking-levels.js`、`rpc-handlers-accounts.js` | 設定 → アカウント | 各社 API、`jose`（JWT） | L |
| モデル一覧（約 1,200） | 一覧の構成、自動更新、OpenCode Go の定義の補完、表示/非表示、コンテキストサイズ、推論レベルの対応づけ | `catalog.js`、`model-*.js`、`opencode-go-*.js`、`rpc-handlers-models.js` | モデル選択欄、設定 → モデル | pi-ai の定義データ（**新版では代わりの定義の元が要る**）、`models.opencode.ai` | M〜L |
| 使用量と料金（約 1,500） | turn ごとの使用量と API 換算額（`score`、1pt=$0.002）、累計、Claude の請求額（Admin API）、利用上限の残り、USD/JPY | `usage.js`(502)、`usage-history.js`、`claude-cost.js`、`claude-limits.js`、`chatgpt-usage.js`、`*pricing*.js`、`shared/usage-score.js` | 回答の下、サイドバー下部、設定 → 使用量 | Anthropic Admin API、Codex app-server（ChatGPT の上限） | M〜L |
| 利用上限のフォールバック（旧版のみ・新版では廃止） | 旧版では利用者が明示した順の候補へ切り替える機能があった。新版では廃止 | `normal-fallback-handoff.js`、`leader-usage-limit.js`、`shared/usage-fallback.js` | — | — | — |

### 2.4 指示・スキル・サブエージェント・ツール

| 機能 | 内容 | 旧版（行） | 画面 | 外部 | 規模 |
|---|---|---|---|---|---|
| パーソナライズ | 題名付きの指示項目。適用先は dsh・GP（新版は Rpi・GP）、Claude Code、Antigravity（新版で追加）から選ぶ。新版はモデル名の一部で適用するモデルを絞れる（`customInstructionItems[].models`） | `custom-instructions.js`、`instructions-plugin.js`、`settings.js` | 設定 → パーソナライズ | — | S |
| スキル（約 310） | 探索（data-formats.md 3.11 の順）、一覧・削除、お気に入りボタン、日本語訳（課金あり）、`/名前`（GP は `$名前`）。新版で過去30日の使用回数と改善（下記）を追加 | `skills.js`、`skill-filesystem-plugin.js`、`skill-translate.js`、`claude-skills.js` | `SkillPicker`、設定 → Skills | dsh の同梱スキルと探索（**新版で自作**） | M |
| goal（約 290） | `/goal` で登録し、完了まで自動で次のラウンド。停止で解除。再起動後は自動継続しない。モデルは自分で goal を作れない（`create_goal` を出さない）。目標ツールを渡さない turn（ローカル LLM の「目標（/goal）」= `localLlm.goals` が既定のオフ、プリセットの作業役、サイドチャット）では `/goal` を受け付けず、既にある目標もラウンドを進めない。アプリが送ったメッセージ（TM の子の報告、プリセットの自動の報告など）で始まったターンでは、モデルは目標を完了・中断できるが、変更・一時停止・再開はできない（利用者がそのターンに指示を足すとできる） | `goal-*.js` | 通常タスク、TM の dsh の親 | dsh の goal（**新版で自作**） | M |
| サブエージェント（約 1,200） | 同じ種類の子（dsh 内）、別の種類への橋渡し（`subagent` MCP、時間切れ 6 時間）、委託先の設定、パネル表示 | `subagents.js`(537)、`subagent-bridge*.js`、`subagent-dsh.js`、`subagent-routes.js`、`subagent-effort-hook.js` | `SubagentPanel`、設定 → モデル | Claude Code、Codex | L |
| MCP の配り方 | タスクの種類ごとに渡す MCP を決める | `mcp-servers.js`(92) | 設定 → 一般 | — | S |
| ブラウザー操作（約 400） | 旧版は Chrome DevTools または Browser Use。新版は [Agent Planet Browser](../agent-planet-browser.md) で Brave・Chrome・Edge を操作 | `chrome-mcp.js`、`chrome-state.js`、`browser-use*.js` | 設定 → 一般 | インストール済みのブラウザー。新版は診断だけ `chrome-devtools-mcp` 1.10.1（Node） | L |
| デスクトップ操作（約 1,200、Windows） | 画面の撮影・マウス・キー、UI 要素の操作 | `desktop-mcp.js`、`desktop-ui.js`、`desktop.js`、`desktop-helper.ps1`(383) | 設定 → 一般 | PowerShell、`agent-desktop` 1.0.2 | M〜L |
| 画像生成（約 250） | Codex の app-server で `generate_image`。直列、5 分未使用で終了 | `imagegen.js`、`imagegen-mcp.js` | 設定 → 一般 | 同梱 Codex、Codex のサインイン | S（GP の後） |
| 会話履歴の検索（約 320、既定オフ） | 保存済み会話を読み取り専用で検索 | `history.js`、`history-mcp.js` | 設定 → 一般 | `~/.claude` | S |

#### 指示文プリセット（新版のみ）

- 新規タスクはプロジェクト名の横の「プリセット」、会話中は入力欄のブックマークから選ぶ（通常・CL のチャット入力・GP・AG）。指示文を下書きの末尾に改行で区切って追加する。添付や入力済みの文は消さず、送信はしない。
- 「追加」「管理」で名前・本文・使用範囲（共通／プロジェクト別）を保存、編集、削除できる。☆を付けると対象のプロジェクト内で先頭に並ぶ。同じサーバーに接続する PC とスマホで共有する。チームの構成プリセットや委託・独立レビューとは別の機能。

#### スキルと AGENTS.md の改善（新版のみ）

利用者が頼んだときだけ、過去の会話を根拠にスキル（SKILL.md）やプロジェクトの AGENTS.md を直す。自動では何も書き換えない（作業後の自動更新・定期実行・専用の差分画面・改善用のモデル設定は作らない）。

- 入口: 設定 → スキルの各行に過去30日の使用回数と「改善」。押すと通常・CL・GP・AG（AG は agy があるときだけ）から選ぶ。使用が 0 回のスキルは押せない。AGENTS.md はプロジェクト行の「…」→「AGENTS.md を改善」で、同じメニューが種類の一覧に替わる。
- 一括監査: 設定 → Skills →「一括監査」で「Skills 全体」か「AGENTS.md 全体」を選び、個別改善と同じ実行方式で未送信の依頼を開く。選択中のプロジェクトはタスクの作業場所で、監査は登録プロジェクトを横断する。対象ファイルがあれば使用歴や会話がなくても開ける。監査は報告のみで、重要・改善・提案の順に根拠と改善案を番号付きで求める。修正はその後に会話で指示する。個別改善の「元に戻す」用の写しは作成・更新しない。
  - Skills は各登録プロジェクトと My PC のスキル一覧を合わせ、共通の探索先は一度だけ調べる。同名で隠れているものや未使用のものも含め、名前別の使用回数を添える。競合・発動漏れ・統合や新設の候補などを調べる。
  - AGENTS.md は共通の指示ファイル（データフォルダと `.agents`）と、各プロジェクトの Git ルートから登録フォルダまでの AGENTS.md（各階層になければ CLAUDE.md）を対象に、配置や矛盾、実態とのずれ、スキル化できる手順などを調べる。未登録の下位フォルダは再帰探索しない。
  - 監査材料は対象のパス一覧と対象範囲の過去30日の会話の抜粋（依頼・追記・最終応答・会話IDなど）。個別改善と同じ入力判定で、スキルを使わなかった場面も含む。監査と改善の依頼自体は材料から除く。
- 個別改善の材料: サーバーがモデルを使わずに、全種類のタスク（通常・CL（チームの Claude の子を含む）・GP・AG。サイドチャットは除く）の保存済み会話から作り、データフォルダの `improve/` にファイル 1 つで書く（data-formats.md 2 章）。スキルは使った turn ごとの「場面」に、依頼、実行中の steer、同じタスクの後続の入力（自動通信だけの turn を飛ばして 5 turn まで。同じスキルを次に使う手前まで）、最終応答、失敗したツールの名前、終わり方を載せる。AGENTS.md はそのプロジェクトのフォルダの会話の入力（依頼と steer）だけ。ツールの入出力、思考、エラーの本文、タスクの指示や MCP の設定は載せない。
- 入力の扱い: 元の履歴は変えない。`pasted_content` の外枠を外し、短くする前に依頼と steer を個別に判定する。チームの指示・報告、自動再開、委託・レビューなどの定型文は除き、中の利用者の追加指示（既定の「なし」を除く）や返信は残す。会話履歴の転載や発言者が曖昧な入力は、新規依頼が混じる可能性があるため「参考」として載せる。長い入力は冒頭と末尾を残す。AGENTS.md の件数は本人の発言候補のみで、参考は含めない。
- 個別改善・一括監査とも、引用の短縮前に Webhook URL（Discord・Slack）、主要な API キー形式、Bearer ヘッダーやパスワード等の設定値を伏せる。保存前にもメタデータを含めて同じ処理を行う。元の会話と復元用スナップショットは変更しない。
- 使用の判定: 通常は `skill` ツールの `input.name`、CL は Claude Code の記録の `Skill` 呼び出しと、`/名前` で読み込まれたスキル（記録の `Base directory for this skill:`）、GP は `$名前`、AG と通常・CL は `/名前`。定型文や転載の中にある `/名前`・`$名前` は数えない。転載の見出しの前に利用者が添えた指定や、ツールなどによる使用記録は残す。前が文頭・空白・日本語などで、後ろがパスやファイル名に続かない語だけを拾い、一覧にある実在のスキル名と照合する（`/XJ`、`/MT:16`、`/usr/bin` は数えない）。GP と AG は自分の判断で使ったスキルを、そのスキルの `SKILL.md` を読む呼び出し（種類が read か execute）から拾う。通常と CL で SKILL.md を読むのは編集作業のことが多いので数えない。過去30日はタスクの turn の開始時刻で、ちょうど 30 日前は含む。改善のタスク自身（本人の依頼文に材料の場所を含む会話）は数えない。
- タスク: 選んだ種類の新しいタスクが開き、入力欄に依頼文（材料と対象のパス、直し方のルール）が入る。自動では送信しない。通常は送信までタスクを作らない。新規タスクの入力欄に下書きや添付があるときと、添付のアップロード中・送信中は、改善依頼を開かずに元の入力を残す。モデルは最後に使った自分のタスク（チーム・プリセットを除く）のもの。CL・GP・AG は開いた時点でタスクができるが、依頼文に手を付けず送信もしないまま別の画面へ移ると消す（窓を閉じた・再読み込みしたときは残る）。モデルはその種類の前回の選択で、送信前にいつもの選択欄で変えられる。作業フォルダは、スキルなら設定 → スキルで選んでいるプロジェクト、AGENTS.md ならそのプロジェクト。
- 直し方のルール（依頼文に入れる）: 本人が別の作業場面で示した要望・訂正を数え、転載や同じ試行を二重に数えない。反例と既存の規則を確認し、2 回以上起きたことだけをルールにし、1 回きりは提案に留める。出来事の記録ではなく「ルール＋理由ひとこと」で書く。足すより直す・削るを優先する。変更ごとに根拠の場面番号（AGENTS.md は会話番号）と会話 ID、あれば turn ID を示す。
- 修正と元に戻す: あとは普通の会話で、編集は各タスクのいつもの承認を通る。「改善」を押して材料を作るときに対象を丸ごと写しておき（スキルはフォルダ、平らなスキルと AGENTS.md はファイル。AGENTS.md が無く CLAUDE.md があればそれ、どちらも無ければ AGENTS.md が無い状態）、変わっていれば同じメニューに「元に戻す」が出る。確かめてから、変えたファイルを戻し、後から増えたファイルを消す。上書き・削除するファイルは、先に写しの横の `replaced/` へ退避する（写しが古いと、改善と関係のない変更まで戻してしまうため。次に戻すときに退避するものがあれば置き換わる）。写しは対象ごとに 1 つで、次の改善で置き換わる（新しい写しを作り終えてから入れ替えるので、写せなかったときは前の写しが残る）。スキルが自分で入れた `.venv`・`node_modules` などと 5MB を超えるファイルは写さず、戻すときも触らない。全体で 100MB を超えるスキルは写せないので改善を始めない。
- 「使うべきなのに使われなかった場面」は拾えない（この方式の限界）。

#### セッションのデータ（新版のみ）

タスクの「開く」→「セッションのデータ」で、そのタスクの右側にパネルを出す（通常・CL・GP・AG。サイドチャット・サブエージェント・チームのパネルとは同時に出さない）。

- スキル: 読み込んだスキルの名前と、読み込んだターンの番号。番号を押すとそのターンへ移る（画面に読み込まれていない古いターンは押せない）。判定は上の「使用の判定」と同じで、スキルのツールの呼び出しは一覧に無い名前でも出す。GP・AG で SKILL.md を読んだだけのものは「読んだ」と添える。
- コンテキスト: 使用率と、会話を要約（圧縮）した回数とそのターン。通常は要約の知らせ（`compaction: true`。それより前の保存は文面で見分ける）、CL は Claude Code の記録の `compact_boundary`、GP は Codex の `contextCompaction` から数える。AG は知らせが来ないので回数を出さない。
- PTC: `js` の呼び出し回数と、1回に呼んだ関数（`read`・`view`・`grep`・`edit`・`sh` など）の平均と最大。関数ごとの合計はマウスを重ねると出る。エンジンが数えた呼び出し（2026-12-12 以降）だけで計算し、それが無いタスクでは出さない。
- モデル・費用（API換算）・ターン数。
- サーバーがモデルを使わずに保存済みの会話から作る（`session.data`）。名前と数だけで、ツールの入出力や要約の本文は出さない。開いたときと、タスクが作業を始めた・終えたときに読み直す。サブエージェントやチームの子の分は含めない。

Agent Planet 自前のタスク（Native／PTC）では、組み込みブラウザーのページ移動・画面確認・入力などは直接使える。コンソール・通信・パフォーマンスなどの高度な操作は、`mcp__chrome__advanced` で操作名を選び、`arguments` を省くと詳細が分かる。実行するには `arguments` を渡す（引数がなければ `{}`）。参照だけではブラウザーは起動せず、モデルに渡すツール一覧も変わらない。ブラウザー設定がオフならこの入口も渡さない。利用者が設定した MCP サーバーと外部エージェントへ渡す定義は変えない。

GP・CL・チームの子は外部のエージェントなので、Agent Desk のツールは**新版でも MCP（stdio か HTTP）として出す必要がある**。Rust にまとめる場合も、サーバーの実行ファイルのサブコマンドか HTTP の MCP が要る。

GPT-6.3 Astra の「持続」は、通常タスクでは OpenAI API キー（従量課金）で選べる。固定の `reasoning.effort` は送らず、[持続推論](https://developers.openai.com/api/docs/guides/persistent-reasoning)の期限 `24h` と `clock` を指定し、ツールの結果を返すときも期限と時計の項目を履歴に残す。ChatGPT サブスクで使う場合は GP のモデル一覧に `persistent` があるときだけ表示し、期限の管理は Codex に任せる。通常タスクの ChatGPT 直結から GP や従量課金へは自動で切り替えない。

### 2.5 ほかの実行方式

| 機能 | 内容 | 旧版（行） | 画面 | 外部 | 規模 |
|---|---|---|---|---|---|
| GP（Codex タスク）（約 1,500） | Codex app-server の会話・承認・質問・steer・`$skill`。別モデルへの付け替え通知が来たら停止。サンドボックスと承認方針は権限から決める | `codex-runner.js`、`codex-app-server.js`、`codex-work-server.js`、`codex-events.js`、`codex-models.js`、`codex-usage.js`、`rpc-handlers-codex.js` | `CodexView`、`CodexModelPicker`、`CodexPermissionPicker`、`CodexQuestionCard`、プロジェクト行の「GP」 | `@openai/codex` 0.177.4（同梱の実行ファイル） | L |
| CL（Claude Code の端末）（約 2,300） | 利用者の `claude` を PTY で動かす。端末表示とチャット表示、hook で状態（実行中・承認待ち・裏の作業）、質問フォーム、承認画面の読み取り、再開、モデル切り替え | `terminals.js`(1268)、`terminal-helpers.js`、`claude-transcript.js`、`conversation-watch.js`、`claude-hook.js`、`claude-question-hook.js`、`claude-code-mode.js` | `TerminalView`、`TerminalChat`、`TerminalPickers` | Claude Code CLI、`node-pty`、`@xterm/headless`・`addon-serialize`・`addon-unicode11` | XL（端末の再現と画面の解析） |
| 画面なしの Claude（約 800） | `claude -p` の stream-json、steer、背景コマンドの待ち（2 時間まで。Monitor だけなら 5 分。返答済みで待つ間は「裏で作業中」と示し、止めても・アプリを終えても返答は届く）、認証方式の確認と課金の同意 | `claude-runner.js`(661)、`claude-auth.js`、`claude-worker-args.js` | `ClaudeAuthConsent`、`AgentView` | Claude Code CLI | M |

CL の要点: hook は SessionStart、UserPromptSubmit、PostToolUse(Failure)、Notification、Stop(Failure)、PostModelSwitch、SubagentStart/Stop と、AskUserQuestion の PermissionRequest（待ち 7 日）。**Stop が届かないことがある**ので、会話ファイルと `~/.claude/sessions/<pid>.json` でも待機中を判定する。答えたあとに背景の作業の知らせ（`<task-notification>`）を受けて Claude Code が自分で始めたターンは、チャット表示でも別のターンにし、依頼の吹き出しの代わりに知らせの1行を出す（前のターンに混ぜると、知らせへの返事が前の依頼の答えに見える）。親から継いだ Claude のセッション用環境変数は除いて起動する。起動引数で `Agent`・`Task` を止める場合がある（サブエージェントの委託先の設定による）。Claude Code は版が上がると画面や記録が変わるので、旧版のテストの録画データを使い回せる。

Antigravity（新版で追加）: 利用者が入れた `agy` を、`claude -p` と同じ実行部品で端末なしに起動する（`--input-format stream-json --output-format stream-json`、2 回目からは `--conversation`）。この形で使うのは委託・独立レビューの担当、サブエージェントの送り先、チームの子。規約（https://antigravity.google/terms/ §6）は、ハーネスを外部のエージェントループの生のモデルとして使うことを禁じる。そのため、このアプリのループ（Rpi の通常タスク）のモデルやフォールバック先には AGY を差し込まない。AGY 自身のループをこのアプリの画面から動かす形は認められているので、AG タスクとチームのリーダーは `agy acp` で動かす（下の「AG タスク」）。認証情報は読まず、アカウントの切り替えもしない。

- 指示: `agy` には指示を渡すフラグがないので、最初のメッセージの前に置く。会話は、AGY が最初のステップを返してから「開始済み」として記録する。その前に止まったら、次は指示ごと新しい会話で送り直す。カスタム指示は、適用先に Antigravity を選んだものだけを渡す。
- 割り込み: 後から送った行は新しいターンになるため、プロンプトを書いたら標準入力を閉じる。作業中の割り込みはできず、送った内容は終わってから渡す。チームの子の画面には「割り込む」を出さない。
- 読み取り専用: `--settings` で `write_file`・`command`・`mcp`・`execute_url`（ブラウザ）・`unsandboxed` などを拒否する。この拒否が `--dangerously-skip-permissions` と一緒に効くことは公式には書かれていないため、二重に守る。(1) 確かめた版（1.5.20 以降の 1.x、読み取り専用の実行を始めるときの `agy --version`）でなければ読み取り専用では起動しない。(2) 読むだけのツール以外が成功したら、その場で止めてエラーにする。
- 書き込み: フルアクセスだけ。作業フォルダー内だけ書ける設定では起動しない（AGY 全体を閉じ込めるサンドボックスがないため）。委託・修正レビューは `danger-full-access` を明示しないと断る。
- 課金: プラン枠を使い切ったあと AI クレジットへ移る `useG1Credits` は、AGY の `~/.gemini/antigravity-cli/settings.json` にしかない。これがオンなら起動しない（その設定だけを読み、認証情報は読まない）。実際の請求額やプラン枠の消費は計算しない。
- 使用量: 終わったステップ（返答とチェックポイント）の `usage` を足す。`result` の `usage` は会話全体の累計なので使わない。`init.model` とステップの使用量が分かれば公開 API の単価で換算する。`SUCCESS` でも終了コードが 0 でなければ失敗にする。
- バージョン: 設定 → 情報で、インストール済みの `agy` のバージョンと検出状態を表示する。「今すぐ確認」はバージョンとモデル一覧を読み直す。モデル一覧を取得できない場合も AG タスクは作成でき、モデル未指定なら agy の既定を使える。
- モデル: 起動時と設定 → 情報から確認したときの `agy models`（タブ区切りと空白揃えの両方を読む）。`agy models` は推論レベルごとに別の ID を返す（`gemini-4-neon-high`、名前は「Gemini 4 Neon (High)」）。画面ではほかのプロバイダーと同じくモデルと推論レベルを分けて選び、保存するのはその ID。名前と ID の末尾に推論レベルが付かないモデルは、レベルなしの 1 つのモデルとして出す。未検出・取得中・取得失敗は `agyStatus` で区別する。サブエージェントの送り先を Antigravity にしてモデルが選ばれていないとき、または使えないモデルのときは、ほかの子を起動せず理由を返す。ツールの説明を作ったあとで送り先が変わったら、その呼び出しは実行しない。
- 探す場所: `AGENT_PLANET_AGY`、PATH、`%LOCALAPPDATA%\agy\bin`、`~/.local/bin`。

AG タスク（新版で追加）: プロジェクトの「AG」ボタンで始める、AGY 自身のエージェントの会話。`agy acp`（Agent Client Protocol、標準入出力の JSON-RPC）を 1 タスク 1 プロセスで起動し、このアプリは画面だけを受け持つ。AGY のループとツールはそのまま使い、モデルの呼び出しを横取りしない。

- 会話: `session/new`（2 回目からは `session/resume`、だめなら `session/load`、それも失敗したら新しい会話にして画面に知らせる）。プロンプトは `session/prompt`。AGY は 1 度に 1 つしか受けないので、作業中は送れない。止めるときは `session/cancel`、10 秒で終わらなければプロセスごと終わらせる。起動中（会話を開く前）に止めたときは、取り消す相手がいないのですぐ終わらせる。最後のターンから 10 分使わないとプロセスを閉じる。アプリの終了時は動いているタスクをまとめて止める。
- 画面: CL タスクと同じ並び。まだ何も送っていないうちは入力欄が画面の中ほどにあり、送ると下に移る。上の帯には状態（待機中・作業中・承認待ち・エラー）と「…」（名前の変更・停止・削除）を出し、名前はダブルクリックでも変えられる。作業中は送信ボタンが停止ボタンになる。GP タスクも同じ帯（`AgentTaskHeader`）と並びを使う。ただしチームの子と旧 AB の作業者は、サーバーが名前の変更と削除を断るので、その操作を出さない。GP は作業中でも追加指示を送れるので、入力欄が空のときだけ停止ボタンにする。確認は `npm run ui:smoke`（偽の `claude`・`agy`・Codex で GP と AG のタスクを開く）と `npm run test:web`。
- 応答の順序: AGY が返す応答と途中経過は届いた順に処理する。応答だけ先に処理すると、最後の文章が届く前にターンが終わってしまうため。
- API 換算: `session/prompt` から使用量とモデルを特定できるターンを、Gemini Developer API または Claude API の公開単価で換算し、回答下にセッション累計を表示する。推論を出力に二重加算しない。既定モデルが不明、Orchestrator などの内訳が不明、使用量や公開単価がない場合は未算定。過去の未算定ターンはそのまま。
- モデルとモード: モデルは GP と同じ「モデルと推論の深さ」の選択で選ぶか、「AGY の既定」。モードは `default`（確認する）・`accept-edits`（編集は自動）・`auto`（自動）・`full-access`（フルアクセス）・`plan`（計画のみ）。`auto` は AGY の自動モードで、作業フォルダー外の書き換えなどは AGY が確認する。`full-access` はこのアプリのモードで、`agy acp --dangerously-skip-permissions` で起動し、AGY のモードは `default` にする（AGY の拒否ルールと危険なコマンドの禁止一覧は効く）。変えると次のターンから新しい接続で使う。新しい AG タスクは、最後に選んだモデル（推論レベルを含む）とモードで始まる（`agyDefaults`、GP の `codexDefaults` と同じ）。保存したモデルを AGY が出さなくなっても別のモデルには替えず、送るときに理由を出す。
- 承認: AGY の `session/request_permission` は、通常タスクと同じ承認カード（`permission.respond`）で答える。どこまで確認が出るかは利用者の AGY 側の設定にもよる。`full-access` でも確認が届いた場合（利用者のフックが `ask` を返すなど）は、アプリが「今回だけ許可」を返す。対象はツールを通すかだけを聞くもの（ACP の `kind` が read・edit・delete・move・search・execute・fetch、または MCP ツールで、「今回だけ許可」が 1 つ）に限り、AGY の質問、計画の確認、知らない種類は画面に出す。ほかのモードでは、チームのツール（`agent-team` の MCP）だけは、利用者がチームを始めたことを承諾とみなして自動で許可する。対象は、このアプリがそのタスクに渡したサーバーのツール（`name` が `mcp_<サーバー>_` で始まるもの）だけ。利用者の AGY 側に同じ名前のサーバーがあっても、渡していないタスクでは確認を出す。
- サイドチャット: AG の本編とは別の、読み取り専用の agy に会話の抜粋と新しい動きを渡す。別のプロバイダーには切り替えない。チームのリーダーである AG タスクにはこのサイドチャットを出さず、チームのサイドチャット（新版）を使う。
- 委託・独立レビュー: チームのリーダーではない AG タスクの「開く」から始められる。親のブリーフ作成と結果の受け取りは AG の本編で行う。
- 会話履歴: サイドバーの「会話履歴を検索」は、AG を含むアプリの保存済み会話の発言・応答を端末上で検索する。検索結果をモデルの履歴ツールへは追加しない。
- モデルの表示: 設定 → モデル → モデルピッカーに表示するモデルで、Antigravity のモデルを推論レベルごとではなくモデル単位で表示・非表示にできる。AG の既定と設定済みの選択は変えない。
- スキル: 入力欄の Skills から選ぶか、文頭に `/名前` を書く。Antigravity の標準フォルダ（プロジェクトの `.agents/skills` など、利用者の `.gemini` 配下）と Agent Planet の設定 → スキルにあるものを一覧にする。同名なら一覧に出る Antigravity 側を優先し、そのコマンドはそのまま agy に送る。Agent Planet 側のものは、明示的に呼ばれたときだけ本文を添える。お気に入りは他の入力欄と共通。
- ツールの表示: ACP の `kind` で通常タスクの名前に合わせる（`execute`→shell、`edit`→edit/write、`read`→read、`search`→grep、`fetch`→web_fetch）。元の情報は項目の `agy` に残す。
- 指示: カスタム指示のうち適用先に Antigravity を選んだものを `_meta.antigravity.systemPrompt.append` で渡す。
- 課金: `useG1Credits` がオンなら起動しない（上と同じ）。開いたままの接続を使うターンの前にも毎回確かめ、オンになっていたら接続を閉じてエラーにする。料金は出さない（プラン内）。
- アプリの終了: 実行中だったターンは、次の起動時に「アプリが終了したため中断しました」として終える。

AG リーダー: チームのリーダーに Antigravity を選ぶと、リーダーは AG タスクになる。チームのツールは、このアプリが出す MCP サーバー（`agent-team`）を ACP の `mcpServers` で渡す。子の報告は AGY への新しいターンとして届ける（作業中なら終わってから）。モードは「リーダーも承認なしで動かす」がオンなら `full-access`、オフなら `default`。動いているチームのリーダーは、AGY の別のモデルへはそのまま（次の agy が新しいモデルで同じ会話を開く）、通常タスク・Claude Code との間は会話の抜粋を渡す新しいリーダーへ切り替えられる（どちらへも、リーダーが待機中のときだけ）。移った元の AG タスクはアーカイブし、チームのツールを外して agy を閉じ、送信（委託の結果の戻りも）を断る。切り替え中は、リーダーへの利用者の送信を断る。

Rust の代わりの候補は、PTY が `portable-pty`、端末の画面の再現が `vt100` か `alacritty_terminal`。ライセンスと、日本語の幅・直列化の再現を採用時に確かめる。

### 2.6 組み合わせの機能

| 機能 | 内容 | 旧版（行） | 画面 | 外部 | 規模 |
|---|---|---|---|---|---|
| サイドチャット（約 440） | タスクの横の読み取り専用の相談。会話の複製（Codex は fork、Claude は `--fork-session`、dsh は抜粋）と、前回からの動きを添える（4 万字まで）。新版はチームにも（リーダー・各子の状態と報告、リーダーの会話、必要なときだけ `team_conversation` で子の会話を参照） | `side-chat.js`、`side-chat-log.js`、`rpc-handlers-side-chat.js` | `SideChat` | 各実行方式 | M |
| チーム（TM）（約 3,600） | リーダー（Claude 端末・dsh タスク・Codex。新版は AGY も）が子（dsh タスク・`claude -p`・Codex。新版は `agy` も）を MCP の `spawn/send/wait/status/read_report/approve/ask_user/close` で動かす。報告の配達、承認の中継、一時エラーの 1 回だけの再開、均等なモデル選択（新版はタグ＝役割での選択と役割ごとの指示も）、親・子の指示、リーダーの変更 | `teams.js`(2491)、`teams-*.js`、`team-config.js`(332)、`team-mcp.js`、`team-harness.js`、`team-child-*.js` | `TeamPanel`、`TeamSettings`、`TeamHarness`、`AgentView`、サイドバーの「TM」 | 2.2、2.5 のすべて | XL |
| カスタムモデル（新版のみ） | 2 つのモデルを 1 つのモデルとして選ぶ（`custom:<id>`）。指揮役が利用者と話し、計画と指示を作って `worker` ツールで作業役へ渡し、結果を確かめて日本語で答える。指揮役・作業役にはこのアプリのモデル、Claude Code、Codex、Antigravity を選べ、推論レベルも別々に設定できる。指揮役の設定はカスタムモデルを選んだときの初期値で、後からタスク側で変更できる（Antigravity はモデル ID に含む）。指揮役の種類で使う場所が決まる（このアプリのモデルは通常タスク、Claude Code は CL、Codex は GP、Antigravity は AG タスクのモデル選択欄。新規の通常タスクの選択欄からも、その種類のタスクを開ける）。前回選んだものは種類ごとに覚える。作業役は子として 1 回ずつ動き（通常・GP タスクはタスクの権限を引き継ぎ、CL はフルアクセス、AG は plan なら読み取り専用・full-access ならフルアクセス・ほかは作業フォルダ内書き込み。Claude Code と Antigravity の作業役は作業フォルダ内書き込みでは断る。サブエージェントのパネルに出る）、結果には前後のスナップショットの差分（アプリ専用の git、フォルダの git は触らない）と利用者が設定した検証コマンドの出力（ファイルが変わった回だけ。変更なしなら未実行と書く。差分が取れない・対象外のファイルがあるときは実行する）、残り回数が付く。指揮役が自分で書かないこと、何を探すかが決まっていて量の多い調査（検索・参照の一覧・ログやテスト結果の要約）を作業役に渡すことは指示で守らせる。依頼の意味や原因の見極めなど判断の要る調査は指揮役が自分で読み、作業役の調査結果は根拠の行を読んで確かめ、「無い」という主張は指揮役が一度検索して確かめる。直す範囲が分かっていれば、調査と変更を分けず 1 回で頼む。作業役の呼び出しは利用者の依頼ごとに合計 30 回、差し戻しは作業ごとに 3 回までが既定。指揮役は差し戻し時に `revisionOf` でその作業の呼び出し番号を指定する。差し戻しの再修正も元の作業に数え、別の作業には持ち越さない。差し戻しも合計に含め、どちらの上限もサーバーが確認する。作業役が失敗しても指揮役に代わりをさせない。指揮役にはサブエージェントを渡さず、サイドチャットとコマンドには作業役を渡さない。チームの子のモデルに選べる（プロバイダー `custom`。指揮役の種類で子の種類が決まり、このアプリのモデルは通常タスク、Claude Code は Claude の子、Codex は Codex の子。子の指示の「自分で全部やる」は作業役に任せる文に替わる。Antigravity が指揮役のものは子の `agy` 実行に作業役のサーバーを渡せないため子にできず、選択欄にも出さない）。リーダー・サブエージェント・委託の行き先には出さない（リーダーはすでに子へ任せる役のため）。Claude Code の作業役は、設定を保存するときに認証（課金経路）の確認を取る | 新版の `bridge/custom.rs` | 設定 → カスタムモデル、モデル選択欄の「カスタム」 | git | M |
| プリセット（委託・独立レビュー）（約 1,300） | 親の会話から短い依頼を作って別担当へ。前後の git スナップショットで差分、指定コマンドで検証、結果を親へ返す | `task-presets.js`(584)、`task-preset-*.js`、`execution.js`、`checkpoints.js`、`source-watcher.js`、`shared/task-preset-*` | `TaskPresets`、タスクの「開く」 | git | L |

新版の Rpi リーダーには、子のモデルや同時実行数を変更しただけでは新しいターンを起こさず、実行中のターンでも次のモデル呼び出しから指示に最新の設定を入れる。報告済みでも `close` していない子は上限に数える。チームツールの成功直後に子の報告や利用者の回答を待つときは、本文なしの正常終了でも再送しない。利用者からのメッセージに対する空応答や通信エラーには通常の再試行規則を適用する。

新版では、リーダーは承認通知にある子の名前と操作ごとの `approval_id` を指定して `approve` で答える。利用者が先に回答した場合など、指定した操作がもう承認待ちでなくても、同じ子の別の操作には回答を適用しない。

チームの定数（`teams.js:51-90`）: 報告の先頭 1,000 字を渡す（新版: 子の承認は呼び出しの全文を改行のまま 8,000 字まで渡し、超えた分は省いた量を書く。チームの画面には全文を出す）、まとめて渡すのは 6,000 字まで、ほかの子の報告を 30 秒待つ、本文の保持は 4 万字・子ごとに 6 件、質問は 20 件、入力中は 4 秒待つ、配達の確認 20 秒・断念 120 秒、承認の待ち 840 秒、再開まで 60 秒。

新版のチームのサイドチャット: チームのリーダー・子の画面の右側で、チームパネルとサイドチャットを切り替えられる。どちらの実行方式のチームでも、このアプリの通常タスク用エージェントの隠れた読み取り専用タスクで動き、モデルと推論レベルはサイドチャットの選択欄で変えられる（選択は `sideChatChoices.team` に保存）。質問ごとにチームの最新状態（リーダー、各子の担当・状態・最新の報告）と、リーダーの会話の抜粋・前回からの動きを渡し、子の会話全文は渡さない。必要に応じてモデルが読み取り専用の `team_conversation` ツールでリーダーか子 1 人を選んで会話を読む。相談はチームのリーダー・子の会話にも作業にも入らず、チームを操作するツールは渡さない。チームを削除するとサイドチャットも消える。

### 2.7 運用

| 機能 | 内容 | 旧版（行） | 画面 | 外部 | 規模 |
|---|---|---|---|---|---|
| スマホから使う（約 480） | Tailscale のアドレスで別の受け口、QR、token の作り直し、Windows のファイアウォール。PC だけの操作を拒否 | `remote.js`、`firewall.js`、`websocket.js` | `RemotePanel`、設定 → スマホ | Tailscale CLI、`qrcode`、netsh | M |
| 更新・インストール（約 1,700） | 版の確認、GitHub のリリースから入れ替え（失敗したら戻す）、再ビルドして再起動、起動ランチャー、ショートカット、配布 zip | `update-checks.js`、`app-update.js`、`app-restart.js`、`scripts/` | 設定 → 情報 | GitHub、npm、`claude update` | M（**Rust 版は配り方を作り直す**） |
| 調査用の記録 | GPT のキャッシュ調査（任意で有効化、本文は残さない） | `gpt-cache-diagnostics.js` | — | — | S（後回し） |

## 3. 通常タスクで dsh が担っていたこと（ad-agent・ad-tools・ad-sandbox・プロバイダーの要件）

旧版の通常タスクは、`dsh --profile acp` にアプリの設定と読み込み時フックを重ねて動かしていた（`runtime.js`、`dsh-config.js`(417) など。付録の「dsh の実行と調整」は 31 ファイル 1,817 行で、PTC・goal・出力速度・スキル・指示・サブエージェントのフックはそれぞれの分類に数えた）。以下は新版で自分で持つ必要があるもの。dsh の部品の名前は `@deepseek-ai/dsh-base` の `cordis.patch.yml` にあるもので、**名前を並べた部品の細かい挙動は読んでいない**（実装する担当が必要な分を確かめる）。

| 区分 | 内容 | 旧版・dsh |
|---|---|---|
| 組み込みツール | 読み・書き・編集、検索（glob/grep）、シェル（Windows は PowerShell）と背景ジョブ、Web 検索と取得、TODO、利用者への質問、MCP のツールとリソース | `tool-fs`、`tool-fs-search`、`tool-pwsh`/`tool-bash`、`tool-jobs`、`tool-web`、`tool-todo`、`user-questions`、`mcp-resources` |
| ローカル LLM の最大出力 | 「自動」はサーバーの出力上限を優先し、通知がなければコンテキスト長の 1/4（1,024〜32,768 トークン）、長さも不明なら 8,192 とする。思考と回答の合計が対象。送信時は入力に応じて残りの枠に収める。 | `ad-provider-chat`、`ad-config` |
| プロジェクトの指示の読み込み | Rpi はアプリのデータフォルダと `~/.agents` の `AGENTS.md`、Git ルートから作業フォルダまでの `AGENTS.md`・`CLAUDE.md` と各 `.local.md` を読む。各階層で同じ内容・`@AGENTS.md` だけの再参照は重ねない。利用者とプロジェクトの上限は各 65,536 B（ローカル LLM は既定 8,192 B、0 で無効）。深い階層の指示は読み取り時に追加し、先に書き込もうとしたときは指示を返してその変更を保留する。PTC の対象と制約は `docs/ptc.md` を参照。 | `agent-instructions` |
| 権限とサンドボックス | 読み取り専用: 書き込みは拒否し、必要なら承認を求める。ワークスペース: 中の編集とコマンドは自動、外は承認。フルアクセス: 制限も承認もなし。承認は ad-agent の `Hooks::before_tool_call`（非同期で `Allow`/`Rewrite`/`Deny` を返すので、利用者の回答を待てる。2026-11-29 時点）に載せられる。**この決定には「サンドボックスの外で実行する」指定がなく、画面の選択肢（`PermissionOption`）に当たる型もまだない** | `sandbox`、`sandbox-policy`、`approval`、`permission`、`session-policy-plugin.js` |
| 要約（compaction） | 手動と自動。自動判定はコンテキストサイズの 85% と、返答枠と 8,032 トークンの余白を引いた値の小さい方。小さな文脈で余白を確保できない場合は半分。Rpi は自動要約の判定時に[古いツール結果の一括退避](../rpi-context.md)で十分な空きを作れる場合だけ退避し、要約を見送る。チームの親・子もメインセッションと同じ基準を使う | `compaction-basic`、`tool-result-pruner`、`compaction-*`、`context-overflow-*`、`output-budget.js`、`team-child-compaction.js` |
| 大きな出力と画像 | Rpi は通常、各ツールの表示上限内で原文を渡す。保存済みの中略部分は `recall` で取得できる。ローカル LLM の強い省略では 2,048 文字超を抜粋にする。シェルの表示上限・`grep` の 250 件・PTC のセル表示上限の手前で取り込む。ツール側の探索上限や読み取り範囲を超えた部分は対象外。画像は初回そのまま渡す | `spill-policy`、`image-offload`、`acp-image-hook.js` |
| 検索の出力の上限 | ripgrep の出力を全部ためず、先頭の完全な行だけ残し、一部であることを示す | `fs-search*.js` |
| 再試行 | GPT（SIWC）の経路は最大 8 回（待ちは 1 秒から 30 秒、ゆらぎ 0.2。`dsh-config.js:137-141, 198`）。コードの注記では dsh の既定は 5 回・最大 10 秒。対象は一時的な通信の失敗・5xx・途中の切断・429 のレート制限で、認証、ほかの 4xx、恒久的な課金・残高・利用枠の不足は再試行しない。暗号化された推論は保持し、失敗回数だけで文脈を削らない | `dsh-config.js`、`retry-*.js`、`siwc-usage-error.js` |
| SIWC の通信 | `store:false` で必要な履歴を毎回送る。`response.completed` を確認して成功とする。タスクごとに WebSocket を保ち、使えなければ同じ要求を HTTP/SSE で送る（`AGENT_DESK_SIWC_TRANSPORT=http` で固定）。**プロンプトキャッシュが確実なのは 1 本の接続の中だけ**。未対応の引数は送る直前に除き、推論レベルはモデルが受ける値に写す。無音が 600 秒続いたら時間切れ（再試行の対象） | `siwc-socket.js`、`siwc-request.js:135`、`siwc-client.js` |
| 異常な出力の打ち切り | ツール引数で JSON の文字列の外に空白が 8,192 文字を超えて続いたら、未完成の呼び出しは実行せず、同じモデルに再送する。空白による再送は 1 応答につき通常の再試行枠のうち最大 2 回。引数の末尾 32,768 文字が 64 文字以内の並びの繰り返し（まれな 1 文字のずれを含み、1 文字の連続は除く）なら停止し、途中の切断と同じように再試行する | `siwc-stream-guard.js` |
| モデルを黙って替えない | Anthropic のサーバー側フォールバック（`fallbacks` とベータのヘッダー）を**送らない**。混雑は通常の再試行にする | `fast-mode-hook.js` の `withoutServerFallback` |
| MCP | 起動の並列化、ツール呼び出しの時間切れの調整、指示文（instructions）をシステムプロンプトに入れる、渡す MCP はタスクごと | `mcp-startup*.js`、`mcp-timeout*.js` |
| そのほかの働き | 同じツールの繰り返しの注意、時間切れの方針、推論トークンの内訳の保持、出力速度の元になる本文と思考の差分、セッションの保存と再開、使用量の記録 | `repeat-tool-reminder`、`timeout-policy`、`reasoning-usage-*`、`output-speed-*`、`session-persistence-jsonl` |
| サブエージェントとスキル | `subagent`（続けて指示できる子、fork を含む）と制御ツール、スキルの一覧と呼び出し。設定でオフにでき、固定モデルの `subagent_*` を足せる | `subagent*`、`tool-skill`、`subagent-policy-plugin.js` |
| 通信の抑制 | 利用状況の送信（OTel）はオフ。DeepSeek へのログと一覧の送信は作らない | `dsh-env.js`、`dsh-config.js:241-246` |

## 4. 移す順番の案

`docs/plan.md` の第1波 → 統合 → 第2波以降 に合わせた。矢印は「前の段が要る」。同じ段の中は並行できる。

```
0 部品（第1波）: ad-core → ad-agent / provider×3 / ad-sandbox / ad-tools / ad-mcp / ad-server の骨格
      ↓
1 通常タスクが一周する
      ↓
2 日常に使える土台 ──→ 3 エージェントの質
      ↓                    ↓
      ├──→ 4a GP（Codex）  4b CL（端末）→ 画面なしの Claude
      ↓                    ↓
5 サブエージェントの橋渡し・サイドチャット・goal
      ↓
6 チーム（TM）→ プリセット
      ↓
7 運用（使用量の画面、スマホ、更新と配布）と追加のツール
      ↓
8 （旧データの取り込みは作らない。2026-11-30 利用者が判断）→ 利用者の並行運用と乗り換え
```

| 段 | 中身 | 依存 | 規模 | できたかの確認 |
|---|---|---|---|---|
| 1 | 受け口・認証・hello（**全キーを空の値でも返す**）、設定の読み書きの最小、`thread.create/get/send/cancel/remove`、受領記録と `thread.messageStatus`、会話の保存と配信、再起動後の再開 | 0。プロバイダーは 1 つで足りる | L | 偽のモデルサーバーで、作る → 流れる → 止める → 再起動 → 続き |
| 2 | プロジェクトと My PC、権限モードと承認、添付、名前・ピン・アーカイブ、ファイルを開く、設定の全タブの保存、API キー、SIWC のログイン、モデル一覧と推論レベル | 1 | L | 旧版と同じ操作が画面でできる |
| 3 | 要約、再試行と打ち切り、steer と予約送信、プロジェクトの指示、パーソナライズ、スキル、MCP（まずブラウザー）、turn の使用量と score、出力速度 | 1（承認は 2） | L | 3 章の項目ごとの自動テスト |
| 4a | GP タスク、画像生成 MCP、ChatGPT の利用上限 | 2。Codex の同梱方法を先に決める | L | 偽の app-server と、利用者の同意を得た実機確認 |
| 4b | CL の端末と会話表示、続けて画面なしの Claude と認証・課金の同意 | 2 | XL | 録画した記録と画面で再現。実機確認は最後 |
| 5 | goal、同じ種類のサブエージェントとパネル、橋渡し、サイドチャット（利用上限のフォールバックは新版では廃止） | 3、橋渡しは 4a・4b | L | — |
| 6 | TM（まず Rpi のリーダー＋自前の子、次に Claude と Codex の子、最後に端末のリーダー）、続けてプリセット | 3、4a、4b、5 | XL | 偽のモデルで報告の配達・承認・再開 |
| 7 | 使用量の累計と料金の画面、スマホ接続、更新と配布、デスクトップ操作、会話履歴の検索、Command Code などの一覧の自動更新 | 2（使用量は 3） | L（合計） | — |
| 8 | 旧データの取り込み（作らない） | — | — | — |

順番の理由と注意:

- **hello と未実装の RPC を早く整える。** 画面は流用するので、hello のキーが欠けると画面が壊れるおそれがある。未実装のメソッドに `unknown request:` を返すと「サーバーが古いまま動いています」と表示されるので、「この機能はまだ移していません」のような別の文を返す。
- GP と CL は互いに依存しないので並行できる。どちらも外部のプログラムの版に追従する作業が続く。
- TM は全部の実行方式の上に乗るので最後。リーダーを「通常タスク（GPT）」にする形は 3 と 5 までで作れる。

## 5. 先に決めること（利用者か統合担当の判断が要るもの）

| 項目 | 内容 | 仕様側の勧め |
|---|---|---|
| 権限モードの直列化 | `ad-core` の `FullAccess` を `danger-full-access` にする | 直す（必須） |
| 承認の流れ | 通常タスクの承認カードに必要。差し込み口は ad-agent の `before_tool_call` にある | 承認後に権限を上げて 1 回だけ実行する方法（ad-tools・ad-sandbox への渡し方）と、画面の選択肢の型を決める |
| Node への依存 | `chrome-devtools-mcp`、`agent-desktop`、`@openai/codex` の入手と更新 | ブラウザーの通常 26 操作は Rust で実行。DevTools のトレース分析・Lighthouse 監査でのみ単発の Node を起動 |
| モデル定義の元 | 旧版は pi-ai の定義と価格を使う | 段 2 の前に決める |
| 対応 OS | 旧版は Windows が中心で、CI は Ubuntu も通す。`plan.md` のサンドボックスの記述は Windows | Windows を先にし、ほかは「未対応」と表示する |

## 6. 旧版の docs とコードの食い違い（コードを正とした）

| docs | 食い違い |
|---|---|
| `docs/features.md`「権限モードについて」 | 「鉛筆ボタン」（末尾の相談指示の切り替え＝Plan）の記述が残る。Plan は削除済みで、画面にそのボタンはない（鉛筆の絵は「名前を変更」だけ。予約中のメッセージの `Plan` の印はコードに残る） |
| `docs/architecture.md` | 出力速度と API 換算の説明に、削除済みの AB の画面・集計が残る |
| `docs/team.md`（リーダーのフォールバック、子の goal、親の待機、画面、削除、子の文脈予算） | 削除済みの eco を今もある機能として書いている |
| `docs/team.md`「観測者」 | 旧版には実装があるが、新版では対象外 |
| `docs/features.md`・`team.md` の PTC | 旧版には実装があるが、新版では対象外 |

読んだのは `features.md`、`architecture.md`、`team.md` の 3 つで、気づいた食い違いを挙げた（全文を 1 行ずつコードと突き合わせてはいない）。ほかの docs（`codex.md`、`task-presets.md`、`remote.md`、`usage.md` など）は確認していない。3 章の数値のうち、GPT の再試行の回数と間隔、無音の時間切れ、打ち切りの長さはコードで確かめた。再試行の対象の分け方、コンテキストの目安、指示ファイルの読み込み、権限モードの働きは旧版の docs と dsh の README に基づく。

## 付録: server/ の分類ごとのファイルと行数

192 ファイル（.js と .ps1）を 1 つずつ分類に割り当てた機械集計。合計は 29,355 行。ファイル名は server/ からの相対。

| 分類 | 数 | 行 | ファイル(行) |
|---|---|---|---|
| PTC（自作版を後で入れる） | 13 | 531 | ptc-bridge.js(101) ptc-data.js(29) ptc-errors-hook.js(21) ptc-guidance.js(60) ptc-hook.js(16) ptc-patch.js(32) ptc-program-error.js(59) ptc-results-hook.js(16) ptc-results-patch.js(60) ptc-runtime-patch.js(28) ptc-sdk-hook.js(18) ptc-sdk-patch.js(45) ptc.js(46) |
| 観測者（対象外） | 4 | 293 | team-observer-actions.js(101) team-observer-data.js(103) team-observer-mcp.js(79) team-observer-policy.js(10) |
| サーバー基盤 | 12 | 2776 | index.js(1238) paths.js(58) http-routes.js(257) websocket.js(117) json-file.js(149) data-lock.js(38) single-instance.js(192) code-stamp.js(47) memory-watch.js(28) process-tree.js(69) settings.js(452) rpc-handlers-workspaces.js(131) |
| ファイルと OS 連携 | 6 | 700 | file-refs.js(126) project-colors.js(39) system.js(191) pick-folder.ps1(153) open-front.ps1(172) open-terminal.ps1(19) |
| 通常タスク | 7 | 2326 | threads.js(1571) thread-utils.js(134) transcript.js(183) transcript-writer.js(154) attachments.js(84) image-attachments.js(22) rpc-handlers-threads.js(178) |
| goal | 7 | 293 | goal-command.js(25) goal-hook.js(25) goal-patch.js(148) goal-tool-hook.js(19) goal-tool-patch.js(38) goal-wait-hook.js(16) goal-wait.js(22) |
| 出力速度（フックを含む） | 5 | 330 | output-speed-bridge.js(71) output-speed-hook.js(18) output-speed-patch.js(17) output-speed.js(128) codex-output-speed.js(96) |
| プロバイダーと認証 | 18 | 2448 | siwc-client.js(264) siwc-models.js(103) siwc-request.js(269) siwc-route.js(29) siwc-socket.js(244) siwc-stream-guard.js(106) siwc-usage-error.js(73) chatgpt-login.js(218) credentials.js(124) key-check.js(95) local-llm.js(135) command-code.js(169) responses-events.js(34) web-search.js(87) web-search-plugin.js(48) gpt-cache-diagnostics.js(238) thinking-levels.js(27) rpc-handlers-accounts.js(185) |
| モデル一覧 | 9 | 1241 | catalog.js(167) model-catalog.js(288) model-choice.js(11) model-registry.js(50) model-updates.js(326) opencode-go-catalog.js(78) opencode-go-models.js(103) opencode-go-registry.js(186) rpc-handlers-models.js(32) |
| 使用量と料金 | 11 | 1529 | usage.js(502) usage-history.js(335) claude-cost.js(216) claude-limits.js(52) chatgpt-usage.js(107) equivalent-pricing.js(114) pricing-rates.js(55) deepseek-pricing.js(26) fast-mode.js(21) codex-usage.js(72) claude-usage.js(29) |
| フォールバック | 2 | 86 | normal-fallback-handoff.js(80) leader-usage-limit.js(6) |
| スキル | 4 | 306 | skills.js(71) skill-translate.js(148) claude-skills.js(43) skill-filesystem-plugin.js(44) |
| パーソナライズ | 2 | 49 | custom-instructions.js(17) instructions-plugin.js(32) |
| サブエージェント | 7 | 1205 | subagents.js(537) subagent-bridge-mcp.js(121) subagent-bridge.js(304) subagent-dsh.js(45) subagent-routes.js(135) subagent-effort-hook.js(32) subagent-policy-plugin.js(31) |
| MCP の配り方 | 1 | 92 | mcp-servers.js(92) |
| ブラウザー操作 | 4 | 415 | chrome-mcp.js(126) chrome-state.js(49) browser-use-mcp.js(187) browser-use.js(53) |
| デスクトップ操作 | 4 | 1240 | desktop-mcp.js(489) desktop-ui.js(263) desktop.js(105) desktop-helper.ps1(383) |
| 画像生成 | 2 | 248 | imagegen-mcp.js(122) imagegen.js(126) |
| 会話履歴の検索 | 2 | 315 | history.js(236) history-mcp.js(79) |
| GP（Codex） | 6 | 1530 | codex-runner.js(581) codex-app-server.js(631) codex-work-server.js(45) codex-events.js(88) codex-models.js(98) rpc-handlers-codex.js(87) |
| CL（端末） | 8 | 2340 | terminals.js(1268) terminal-helpers.js(358) claude-transcript.js(369) conversation-watch.js(115) claude-hook.js(46) claude-question-hook.js(54) claude-code-mode.js(30) rpc-handlers-terminals.js(100) |
| 画面なしの Claude | 3 | 813 | claude-runner.js(661) claude-auth.js(145) claude-worker-args.js(7) |
| チーム | 10 | 3580 | team-child-compaction.js(77) team-child-plugin.js(43) team-config.js(332) team-harness.js(77) team-mcp.js(193) teams-launch.js(114) teams-prompts.js(137) teams-report.js(71) teams-store.js(45) teams.js(2491) |
| プリセット | 6 | 1284 | task-preset-policy-plugin.js(14) task-preset-protocol.js(77) task-presets.js(584) execution.js(295) checkpoints.js(253) source-watcher.js(61) |
| サイドチャット | 3 | 442 | side-chat.js(298) side-chat-log.js(135) rpc-handlers-side-chat.js(9) |
| スマホ接続 | 2 | 482 | remote.js(386) firewall.js(96) |
| 更新と再起動（server/ の分） | 3 | 644 | update-checks.js(346) app-update.js(235) app-restart.js(63) |
| dsh の実行と調整（3 章） | 31 | 1817 | runtime.js(339) dsh-config.js(417) dsh-env.js(26) dsh-compatibility.js(229) session-policy-plugin.js(26) acp-image-hook.js(16) compaction-hook.js(24) context-overflow-hook.js(18) fast-mode-hook.js(62) fs-read-hook.js(19) fs-search-hook.js(19) mcp-image-hook.js(16) mcp-startup-hook.js(16) mcp-timeout-hook.js(24) opencode-catalog-hook.js(31) reasoning-usage-hook.js(17) retry-hook.js(51) steer-hook.js(31) compaction-patch.js(61) context-overflow-patch.js(13) fs-read-patch.js(14) fs-search-patch.js(35) image-base64-patch.js(14) mcp-startup-patch.js(8) mcp-timeout-patch.js(23) reasoning-usage-patch.js(26) retry-patch.js(78) steer-patch.js(37) mcp-startup.js(26) output-budget.js(6) fs-search.js(95) |
