# 保存データの仕様（旧版の書き出し）

- 出典: 旧版 `F:\Agent-Desk-DSH`（コミット `6a1613b`）の `server/`。旧版の実データフォルダは開いていない。以下はコードから読んだ形。
- 画面との受け渡しの形は [protocol.md](protocol.md)。
- 「取り込み」の列と 4 章は計画時のメモ。旧データの取り込みは作らないことにした（2026-11-30 利用者が判断）。

## 1. 基本

### 1.1 場所

`AGENT_DESK_HOME` があればそこ。なければ次の場所（`server/paths.js`）。

| OS | 既定 |
|---|---|
| Windows | `%APPDATA%\AgentDesk` |
| macOS | `~/Library/Application Support/AgentDesk` |
| その他 | `$XDG_CONFIG_HOME/agent-desk`（既定 `~/.config/agent-desk`） |

新版の既定はこれと別にする。旧フォルダは読み取りだけにする（AGENTS.md）。

### 1.2 書き込みの約束（`server/json-file.js`、`data-lock.js`、`single-instance.js`）

- JSON は一時ファイルに書いて fsync してから rename する（Windows は rename を再試行）。
- 読めない（壊れた）JSON は `<名前>.corrupt-<時刻>` に退避して既定値を使う。退避できなければ上書きしない。`task-presets/state.json` と `threads/<id>.live.json` は退避せず失敗にする。
- よく書くファイルは 250ms まとめて書く（`debouncedWriter`）。
- 同じデータフォルダを使うプロセスは 1 つだけ。Windows は名前付きパイプ `\\.\pipe\agent-desk-data-<sha256(小文字にした realpath)>`、Linux は abstract socket、ほかは `.agent-desk-owner.sock`。
- `server.json`（`{port,token,pid}`）で起動中のサーバーを見つけ、`successor.json`（`{pid,codeStamp}`）と `app-update/handoff.json` で新しいプロセスへ引き継ぐ。再起動・更新のときは、続きを送るタスクを `app-update/resume.json`（`[{kind: "thread"|"terminal"|"codex"|"agy", id}]`）で渡す。

**取り込み時の注意:** 旧版が起動中だと書きかけがあり得る。取り込みは旧版を止めて行うよう案内するか、上の名前付きパイプが取れないことを確かめて知らせる。読むだけでも旧フォルダに `.corrupt-*` を作らないよう、取り込み側では退避の処理を使わない。

## 2. 一覧

「取り込み」の意味: **必要**（なければ利用者の履歴や設定が失われる）／**任意**（その機能を移すとき、または利用者が望むとき）／**確認**（認証情報などを含む。利用者の同意が必要）／**不要**（作り直せる、または対象外）。

| パス（home からの相対） | 中身 | 主に読み書きするコード | 取り込み |
|---|---|---|---|
| `settings.json` | 全体の設定 | `index.js`、`settings.js` | 必要 |
| `threads.json`、`threads/<id>.json`、`<id>.live.json` | 通常タスクの一覧と会話 | `threads.js`、`transcript-writer.js`、`history.js` | 必要 |
| `attachments/` | 添付と生成画像のプレビュー | `rpc-handlers-threads.js`、`attachments.js`、`imagegen-mcp.js` | 必要 |
| `my-pc/` | プロジェクトなしのタスクの作業フォルダ。**利用者のファイルが入る** | `index.js`、各タスク | 必要（4.1） |
| `dsh-home/skills/` | 利用者のスキル（dsh 用の場所） | `skills.js`、`skill-filesystem-plugin.js` | 必要 |
| `dsh-home/AGENTS.md` | 利用者全体向けの指示（利用者が置いた場合だけある）。dsh の `agent-instructions` が読む | dsh | 必要（あれば。3.11） |
| `codex-tasks.json`、`codex-tasks/<id>.json` | GP タスク | `codex-runner.js`、`history.js` | GP を移すとき必要 |
| `codex-home/` | 同梱 Codex の `CODEX_HOME`（認証、スレッドの記録） | `codex-app-server.js`、`codex-work-server.js`、`imagegen.js` | 確認（4.2） |
| `agy-tasks/<id>.json` | AG タスク（新版のみ。3.4.1） | `ad-claude` の `agy_tasks` | 不要（旧版にない） |
| `terminals.json` | CL タスクの一覧 | `terminals.js`、`history.js` | CL を移すとき必要 |
| `team-agents/`、`task-preset-agents/`、`side-chat-agents/`、`subagent-agents/` | 画面を持たない Claude・Antigravity の記録 | `claude-runner.js` | 任意（各機能と一緒に） |
| `teams.json`、`teams/<teamId>/`、`claude-auth-consent.json` | チーム | `teams.js`、`teams-store.js`、`teams-launch.js` | 任意 |
| `side-chats.json` | サイドチャット | `side-chat.js` | 任意 |
| `task-presets/` | 委託・レビュー | `task-presets.js`、`checkpoints.js`、`execution.js` | 任意 |
| `usage-history.json` | ローカル使用量の日別集計 | `usage-history.js` | 任意（4.3） |
| `skill-translations.json` | スキル説明の日本語訳（**課金して作ったもの**） | `skill-translate.js` | 任意 |
| `sessions/<sessionId>.jsonl`、`tool-history/<sessionId>/<id>.json`（新版のみ） | Rpi のモデル用履歴と、同じセッションだけで参照するツール結果。結果を保存できたときだけ `tool_result` に `archive`（`id`、退避後は `evicted_at` と削減見積もり `evicted_tokens`。旧記録では後者なし）を付ける。セッション削除時に一緒に消す。既存の会話履歴検索には含めない | `ad-server/src/tasks/{store,tool_history}` | 対象外 |
| `improve/`（新版のみ） | スキルと AGENTS.md の改善の材料（`skill-<名前>.md`、`agents-<ハッシュ>.md`）・一括監査の材料（`audit-skills.md`、`audit-agents.md`。種類ごとに上書き。いずれも**過去の会話の利用者の発言と最終応答を含む**）と、改善の前に写した対象（`snapshots/<ハッシュ>/manifest.json` と `files/`。元に戻したときに上書き・削除したファイルは同じ場所の `replaced/`）。features.md 2.4 | `crates/ad-server/src/skills/improve/` | 対象外 |
| `dsh-home/.credentials.yaml` | API キー、ChatGPT（SIWC）の認可 | `credentials.js` | 確認（4.2） |
| `remote.json` | スマホ接続の token | `remote.js` | 不要（接続し直し） |
| `chrome-tool-profile/`、`chrome-tool.json` | 従来のブラウザー操作用プロファイル（**ログイン状態を含む**）。新版のデータフォルダー内にある場合は 起動元の記録・移行済みの製品名・インストール済み製品に一意に一致する `Last Version` のいずれかで製品を確認したときだけ再利用 | `chrome-mcp.js`、`chrome-state.js` | 確認 |
| `browser-tools/<製品>/chrome-tool-profile/`、同階層の `chrome-tool.json`（新版のみ） | Agent Planet Browser の製品別プロファイルと接続先。**ログイン状態を含む** | `ad-browser/src/{product,state}.rs` | 対象外 |
| `browser-profile/` | アプリの窓のプロファイル | `system.js` | 不要 |
| `browser-use/` | browser-use の Python venv | `browser-use.js` | 不要（作り直し） |
| `desktop-ui/` | デスクトップ操作の作業場所（画面の文字が残る） | `desktop-ui.js` | 不要 |
| `dsh-home/sessions/` | dsh のセッションログ（`session.v4.jsonl.zstd`） | dsh、`usage.js`、`usage-history.js`、`subagents.js` | 不要（4.3） |
| `dsh-home/cordis.patch.yml`、`team-child.patch.yml`、`team-observer.patch.yml`、`task-preset.patch.yml`、`subagent-<kind>.patch.yml` | dsh の設定の重ね書き | `dsh-config.js` ほか | 不要 |
| `claude-terminal-settings.json`、`claude-team-leader-settings.json`、`claude-instructions.md`、`claude-task-mcp/<id>.json`、`claude-custom-models/<id>.md`（新版のみ。カスタムモデルの CL タスク） | Claude Code に渡す設定（起動のたびに作る） | `terminals.js` ほか | 不要（ただし 4.4） |
| `subagent-bridge.json` | サブエージェント橋渡しの secret | `subagent-bridge.js` | 不要 |
| `catalog.json`、`opencode-go-catalog.json`、`opencode-go-models.json`、`opencode-go-definitions.json`、`command-code-models.json`、`equivalent-pricing.json`、`siwc-models.json`、`model-updates.json` | モデル一覧・価格のキャッシュ | `catalog.js`、`opencode-go-*.js`、`command-code.js`、`equivalent-pricing.js`、`siwc-models.js`、`model-updates.js` | 不要（取り直し） |
| `claude-cost.json`、`claude-limits.json` | Claude の費用と利用上限の最後の値 | `claude-cost.js`、`claude-limits.js` | 不要 |
| `runtime-cwd/` | 空の作業フォルダ | `runtime.js` | 不要 |
| `server.json`、`successor.json`、`app-update/`、`launcher.log`、`launcher.prev.log` | 起動・更新・再起動・ログ。`app-update/` に `restart-plan.json`、`restart.log` も入る | `single-instance.js`、`app-update.js`、`app-restart.js`、`scripts/launch.mjs` | 不要 |

削除済み機能が残していることがあるもの（**すべて取り込まない**）:

| 機能 | 残り方 |
|---|---|
| AB | `ab/`、`ab-agents/`、`ab-lean.patch.yml`、`ab-research.patch.yml`、`ab-write.patch.yml`、タスク記録の `ab` 項目 |
| ターン単位の取り消し（チェックポイント） | `checkpoints/` |
| eco | `teams/execution/`、`eco-child.patch.yml`、`teams.json` の `execution` を持つチーム |
| 観測者（対象外） | `teams/<teamId>/observer-*`、`team-observer.patch.yml`、`observer*` の項目 |

`ab` を持つタスクは旧版でも一覧に出さない作業用のものなので、取り込みで飛ばす。**`task-presets/snapshots/` はチェックポイントと同じコード（`checkpoints.js`）を使うが、プリセットの現役のデータ**で、削除済み機能ではない。

## 3. 各ファイルの形

型の記法は TypeScript 風。`?` は無いことがある項目。時刻はミリ秒の UNIX 時刻。

### 3.1 `settings.json`

1 つのオブジェクト。既定値は `settings.js:48-104`。

| キー | 既定 | 備考 |
|---|---|---|
| `theme` | `"dark"` | |
| `usageCurrency` / `usdJpyRate` | `"USD"` / `null` | |
| `defaultModel` / `defaultEffort` | `null` / `"medium"` | `defaultModel` は不透明な `["provider","id"]` 文字列など |
| `defaultPermissionMode` | `"workspace-write"` | |
| `defaultToolMode` | `"native"` | 新版で追加。新しいタスクの `toolMode`（最後に選んだ値） |
| `codexDefaults` | `null` | GP の前回の選択。新版は `custom?`（前回選んだ `custom:<id>`）も持つ |
| `agyDefaults` | `null` | 新版で追加。AG の前回の選択 `{model, mode, custom?}`（`model` は推論レベルを含む ID、`null` は AGY の既定。`custom` は `custom:<id>`）。チームのリーダーは変えない |
| `sideChatChoices` | `{}` | 新版で追加。`{thread?, team?, codex?, terminal?, agy?}` それぞれ `{model, effort}`。新しいサイドチャットの最初の選択（その種類で最後に選んだもの）。`team` はこのアプリの通常タスク用エージェントのモデル値 |
| `workspaces` / `hiddenProjects` / `lastWorkspace` | `[]` / `[]` / `null` | 絶対パス。`workspaces` は 30 件まで |
| `projectNames` / `projectColors` | `{}` / `{}` | キーは絶対パス。色は番号（0〜23）、`-1` は色なし。起動時とプロジェクトが一覧に加わるときに、未割り当てへ使われていない色を割り当てる（全色が使用中なら最も少ない色）。画面は他のプロジェクトの色を選べなくする（全色が使用中なら選べる） |
| `notifications` | `true` | |
| `anthropicWorkspaceId` | `null` | |
| `providerVisibility` | `{}` | Rpi のプロバイダー ID ごとに選択候補の表示を保存。未指定は表示。Command Code の両経路は `command-code` で一括。 |
| `modelVisibility` | `{}` | 選択欄での表示だけ。AG は `agy:<推論レベルを除いたモデル ID>`、推論レベルなしのモデルはその ID をキーにする |
| `browserTool` / `browserHeadless` | `true` / `false` | ブラウザー操作の有効化と非表示起動。旧版の `browserBackend` は読み込みで捨てる |
| `browserKind` | `"auto"` | `"brave"` / `"chrome"` / `"edge"` / `"auto"`（Chrome → Edge → Brave）。`AGENT_PLANET_CHROME` の明示パスは設定より優先 |
| `desktopTool` / `imageTool` / `historyTool` | `false` / `true` / `false` | |
| `claudeCodeMode` | `false` | |
| `skillButtons` / `favoriteSkills` | `[]` / `{}` | ボタンは 5 個まで。`favoriteSkills` は旧版互換の写し |
| `contextLimits` | `{"openai-codex":null,"anthropic":null}` | 新版の `models` はモデル値をキーにした差分更新。未指定は旧プロバイダー設定を継承、`null` はモデルの既定値、数値はトークン数。 |
| `taskPresets` | `{delegate:{model,effort},review:{…}}` | `reviewDsh`、`reviewClaude`、`reviewAgy`（新版）、`reviewSelected` が増えることがある。新版は `reviewDsh` を `reviewRpi` として読む |
| `subagentsEnabled` / `subagentRoutes` | `true` / `{dsh,cl,gp:{target,model,effort}}` | `subagent-routes.js`。新版では `target` に `agy`（モデルは `agy:<id>`）も選べる。新版はキーと `target` の `dsh` を `rpi` として読む |
| `customInstructionItems` | `[]` | `[{id,title,body,enabled,targets:{dsh,claude,agy},models}]`。`agy`（Antigravity）は新版で追加。古い保存にはなく、オフとして読む（Claude Code 向けの指示を別のハーネスへ広げない）。新版は `targets.dsh` を `targets.rpi` として読む。`models`（新版のみ。空なら書かない）はモデル名の一部（10 個まで・各 64 文字まで・改行とカンマ不可）で、空ならすべてのモデル。指定すると、そのタスク・子・作業役が実際に動くモデル名にどれかが含まれるとき（大文字小文字を区別しない。`claude:`・`codex:`・`agy:` の接頭辞は名前に含めない）だけ適用する。Rpi はモデルの `id` で照合し、毎ターン組み立て直すのでモデルを替えると次のターンから変わる。CL は起動時のモデルで決まり、モデルを指定しない（Claude Code の既定の）タスクには `models` 付きの指示は渡らない |
| `localLlm` | `{baseURL:null,models:[],…}` | `models:[{id,contextWindow?,maxTokens?,timingsPerToken?}]`。キーは credentials 側。新版では設定 → ローカル LLM タブでコンテキスト・ツール削減（`basicTools`, `builtinMcp`, `externalMcp`, `skillCatalog`, `instructionMaxBytes`, `goals`, `subagents`, `webSearch`, `compactPrompt`, `aggressivePrune`）、ローカル用パーソナライズ（`applyPersonalize`, `customInstructions`, `ptcInstructions`）、モデル・推論上書き（`contextWindow`, `maxOutput`, `thinking`, `thinkingReplayChars`, `supportsImages`, `temperature`）を持つ。既定は軽量コーディング（基本ツール＋Web 検索＋指示ファイル 8KB のみオン、MCP・Skills カタログ・パーソナライズ・その他の補助機能はオフ） |
| `localConnections` | `{}` | 追加接続の ID → `localLlm` と同じ設定（任意の `name` を含む）。従来の接続は `main` として `localLlm` に残す。`settings.update` の `localLlm.connectionId` で編集先を指定。登録・削除とモデル取得は専用 RPC。追加先の選択は `["local-llm","@接続ID:モデルID"]`。サーバーには元のモデル ID だけ送る。`localMainRetired` で削除済みの `main` を新規接続に割り当てない。 |
| `customModels` | `[]` | 新版のみ。設定 → カスタムモデル。`[{id, name, orchestrator, orchestratorEffort, worker, workerEffort, maxCalls, maxRevisions, checkCommand}]`（20 個まで）。`id` は英小文字・数字・`-`（64 文字まで）で、選んだタスクのモデルは `custom:<id>`。`name` は 1 行 40 文字まで・重複不可。`orchestrator`・`worker` はこのアプリ自身のモデル（`["provider","id"]`）、`claude:<id>`、`codex:<id>`、`agy:<id>`（`custom:` は入れられない）。指揮役の種類で、使うタスクの種類（通常・CL・GP・AG）が決まる。`orchestratorEffort` は選択時の指揮役の推論レベル（空・省略なら従来どおりタスク側で決める）。`workerEffort` は空なら作業役の既定。Antigravity はどちらもモデル ID にレベルを含める。`maxCalls`（既定 30、1〜30）は 1 回の依頼で作業役に頼める合計回数（差し戻しを含む）。`maxRevisions`（既定 3、0〜29）は作業ごとの差し戻し上限（初回は除く）。既存の `maxCalls` は維持する。`checkCommand`（4,000 字まで、空なら実行しない）は作業役がファイルを変えた回の後にタスクの権限で実行する（変更がないと分かった回は実行しない）。更新は一覧全体を `customModelsBase`（編集を始めたときの一覧）と一緒に送り、食い違えば拒否 |
| `commandCodeZdr` | `false` | |
| `agentTeams` | `TEAM_DEFAULTS`（`team-config.js:52-100`） | `models: [{provider, model, effort, tag?, harness?}]`（子に使えるモデル。24 個まで。**既定は空**。`tag` は新版のみの役割名（12 文字まで・1 行）、`harness` はその役の子への指示（500 字まで）。どちらも空なら書かない。同じモデル・推論レベルでもタグが違えば並べられる（タグは大文字小文字を区別しない））、`leaderProvider`、`toolMode`（既定 `ptc`）、`leader`、`gptLeader`、`dshLeader`（新版は `rpiLeader` として読む。チームの保存も同じ）、`leaderBypass`、`maxChildren`（6）、`batchReports`、`leanChildren`、`personalizeMode` など。旧版と 2026-11 までの新版は子のモデルを二通り（`modelMode` が `free` なら一覧 `freeModels`、それ以外はプロバイダーごとの `{enabled, low, mid}`）で持っていた。`models` が無い保存は読み込みで一覧に直す: チームの保存は使っていた方（低・中なら、オンのプロバイダーのオンでモデルがある枠）、アプリの設定は `freeModels` が空でなければそれを残す。低・中の GPT のモデルでリーダーにしていた場合は `gptLeader.model` に移す。新版はプロバイダー `agy`（Antigravity）を足した。`leaderProvider: "agy"` のときのモデルは `rpiLeader: {provider:"agy", model}`（リーダーは AG タスク）。子のプロバイダーには新版のみ `custom`（`model` はカスタムモデルの `id`、`effort` は指揮役のもの）もある。リーダーには使えない |
| `promptPresets` | 初期6件 | 新版のみ。指示文 `[{id, name, text, workspace, favorite}]`。`workspace` は対象のパス、共通なら `null`。合計100件まで、名前60・本文20,000 UTF-16単位まで。キーがないときのみ初期値となり、全削除した `[]` は維持する。 |
| `teamPresets` | `[]` | 新版のみ。チームの子の構成を名前で保存したもの `[{name, maxChildren, models}]`（`models` は `agentTeams.models` と同じ形で、タグとハーネスも持つ）（保存した順。20 個まで、名前は 40 文字まで）。`agentTeams` はチームを始めるたびに置き換わるので別に持つ。リーダーは含まない |
| `teamTags` | `[]` | 新版のみ。☆を付けた子のタグ `[{tag, harness?}]`（形と制限は `agentTeams.models` のタグ・ハーネスと同じ。保存した順。30 個まで）。チームの設定でタグを編集するときに一覧から選んで付けられ、設定 → エージェントチームで編集・名前変更・削除・追加できる。更新は `{"タグ": {harness, from?}}` をタグ単位（大文字小文字を区別しない）で併合し、`null` で削除。`from` は名前を変える元のタグで、その位置を引き継ぐ（別の保存済みのタグと同じ名前には変えられない） |
| `tmParentHarness` / `tmChildHarness` と `…Enabled` | `""` / `true` | チームの親・子にだけ読ませる指示 |
| `modelAutoUpdate` / `dshUpdateChannel` | `true` / `"latest"` | `dshUpdateChannel` は新版では読み込みで捨てる |
| `remoteAccess` | `false` | |
| `fastModePeriods` | `{anthropic:[]}` | 削除済みの高速モードを使っていた期間。過去の使用量の料金計算にだけ使う |
| `observerModel` | `null` | 対象外 |

読み込み時の移行（`migrateSettings`、`settings.js:24-46`）。新版の取り込みも同じ規則にする。

- `customInstructions` / `customInstructionsEnabled` → `customInstructionItems`（`id:"legacy"`、dsh（新版は rpi）と claude の両方が対象）。
- `fastMode`、`checkpoints`、`ab*Harness*`、`eco*Harness*` は捨てる。新版は `observerModel`、`browserBackend` も捨てる。
- `subagentModels` / `subagentEfforts` → `subagentRoutes`（`subagent-routes.js:81-97`）。
- `favoriteSkills` → `skillButtons`（先頭 5 件）。
- 知らない権限モード（廃止した `chat-web` など）は `read-only`。**権限を広げる方向には移さない。**
- 知らないキーは残す（旧版に戻せるようにするため）。

### 3.2 通常タスク

#### `threads.json`

```ts
{ version: 1, threads: Thread[], createReceipts?: {createId, payloadHash /* 64 hex */, threadId, deleted}[] }

Thread = {
  id, title, workspace, model: string|null, effort: string, permissionMode, toolMode?: "native"|"ptc",
  sessionId: string|null,          // dsh のセッション。新版では再開に使えない
  createdAt, updatedAt, archived, pinned?,
  usage: {used, size} | null,      // コンテキストの使用量
  score?,                          // UsageScore {points, priced, unpriced}
  team?: {id, childId?, role?},    // チームが持つタスク
  preset?: {runId, browser},
  sideChatOf?: {kind, id},         // サイドチャット用の内部タスク（`team` はチームの ID。新版）
  carryover?: "permission"|"resume-failed",  // 次の送信で会話の要約を引き継ぐ
  restoreNote?, ab?,               // ab は AB の作業用（飛ばす）
  queued?: {id, text, images, error?, at}[]  // 新版: 実行中のターンが終わったら次のターンとして送るフォローアップ。
                                   // サーバーが保存して自動で始める（protocol.md §2.5）。旧版は知らないキーとして残す
}
```

- `status` と `pendingApproval` は保存しない（読み込みで `idle` / `false`）。
- 読み込み時の移行（`threads.js:120-146`）: `toolMode` がなければ `native`、`chat-web` は `read-only`。
- 受領記録が壊れている、または存在するはずのタスクがないと読み込みは失敗する。

#### `threads/<id>.json` と `<id>.live.json`

```ts
<id>.json      = { version: 1, turns: Turn[], receipts: Receipt[], revision: string }
<id>.live.json = { version: 1, revision: string, turn: Turn }   // 実行中の turn だけを頻繁に書くための差分
Receipt = { messageId, payload: {text, images}, status: "accepted"|"pending", kind: "send"|"steer", turnId }
```

`live.revision` が本体の `revision` と同じときだけ、同じ `id` の turn を差し替える（違えば古いので捨てる。`transcript-writer.js:19-30`）。**取り込みでは live も併合する。**

#### Turn（`transcript.js`）

```ts
Turn = {
  id, startedAt, endedAt: number|null,
  status: "running"|"done"|"cancelled"|"error", stopReason: string|null,
  error: {message, detail?}|null,
  user: {text, images: ImageRef[], messageId?},
  items: Item[],
  usage?: TurnUsage, totalScore?: UsageScore,
  outputSpeed?,                    // done のものだけ保存
  timing?: TurnTiming,             // 新版: Rpi・CL・AG・GP の時間内訳。測れない実行方式と古い保存には無い
  executedModel?
}
Item =
  | {type: "agent"|"thought", id, text}
  | {type: "tool", id, name, kind, status: "pending"|"in_progress"|"completed"|"failed",
     input?, output?: string /* 24000 字を超える分は中間を省略 */, startedAt?, endedAt?, locations?,
     parentCallId?, rootCallId? /* PTC の子呼び出し */, decision?: "allowed"|"rejected"|"cancelled",
     changes? /* 新版: PTC の js が変えたファイル。[{path, diff, added, removed, created?, truncated?}]（ptc/engine/PROTOCOL.md） */,
     ops? /* 新版: PTC の js が各関数を呼んだ回数。{view: 5, sh: 1}。2026-12-12 より前の保存と、時間切れで終わった呼び出しには無い */}
  | {type: "notice", level, text, compaction?: true /* 新版: 会話を要約した知らせ */}
  | {type: "plan", id: "plan", entries}   // 削除済みの Plan。表示だけ
  | {type: "steer", id, text, images, at, messageId?, delivery?}
```

`TurnTiming`（新版、camelCase）は `{ttftMs, generationMs, toolsMs, retryMs, requests, retries}`。ターンの中を次の 4 つに分けたミリ秒と、モデル要求の回数（再試行を含む）・再試行の回数。`ttftMs` は要求を送ってから最初の出力（本文・思考・ツール呼び出し）まで、`generationMs` は最初の出力からストリームの終わりまで、`toolsMs` はツール実行の区間の和集合（並列の重なりを二重に数えず、承認待ちとフックは除く）、`retryMs` は失敗して捨てた要求と送り直す前の待ち（プロバイダー内部の再送を含む）。4 つに入らない時間（要約・承認待ち・フック等）は `endedAt - startedAt` との差になる。Rpi はエージェントのターン（モデル要求 1 回とそのツール実行）ごとに測ってターンへ足し、途中で止まった・失敗したターンにもそこまでの分を残す。GP（Codex）も同じ形で持ち、アイテムのサーバー時刻（`startedAtMs`/`completedAtMs`）と受信時刻から応答待ち・生成・ツール（承認待ちを除く）・再試行（`error` の `willRetry: true`）を測る。`requests` は `usage.requests`（応答数）に `retries` を足した値。CL（画面なしの `-p` 実行）は `--include-partial-messages` の stream_event の受信時刻から、AG の stream-json はステップの `duration_seconds` を優先して不足分を受信時刻で補い、AG の ACP はチャンク・tool_call・permission の受信時刻から測る（ACP は要求回数が分からないので `requests` は 0、承認待ちは permission 要求から回答までをツール時間から除く）。CL と AG は再試行を測れないので `retryMs`・`retries` は 0。測れない項目は 0 のまま。CL の画面あり（TUI）はトランスクリプトから TTFT と生成を分けられず、ツールも承認待ちを除けないため `timing` を付けない。古い保存と、時間内訳を持たない実行方式のターンには `timing` が無い。

読み込んだとき `running` の turn は、`error`「アプリの終了により中断されました。」にする（`threads.js:182-215`）。

### 3.3 `attachments/`

- 画像は `<uuid>.<ext>`（png / jpg / gif / webp）、ほかは `<uuid>/<元の名前を安全にしたもの>`（`attachments.js`）。`ImageRef.file` はこの相対名。
- 画像生成ツールのプレビューもここ。会話では、ツール出力の `[agent-desk-preview] <file>` の行で参照する。
- 通常タスク（Rpi）でツールの結果に入った画像（スクリーンショットなど）もここに保存し、ツールの項目の `images`（ファイル名の配列）で参照する。サブエージェントの項目には付けない。
- 通常タスクを削除するとき、そのタスクの添付（ツールの画像を含む）を消す。AGY・GP タスクを削除するとき、そのタスクのメッセージの画像添付を消す（ツール生成画像のプレビューは消さない）。
- 取り込みはファイル名を変えずにコピーする（会話から名前で参照するため）。

### 3.4 GP タスク

`codex-tasks.json` は ID の配列。`codex-tasks/<id>.json`（`codex-runner.js:36-92, 167-181`）:

```ts
{ id, title, workspace, model: string|null, effort: string|null,
  custom?,                         // 新版のみ。`custom:<id>` で動くタスク（model は指揮役）
  accountKey,                      // sha256([email, workspaceName])。別アカウントでの再開を防ぐ
  permissionMode, instructions, mcpServers, permissionPolicy: "ask"|"deny",
  sessionId,                       // Codex の thread id
  status: "idle"|"running"|"done"|"error"|"stopped", createdAt, updatedAt, archived, pinned,
  turns: Turn[], score?, tokenTotal, usage?, team?, subagent?, sideChat?, ab? }
```

一覧で送る形は `turns`、`instructions`、`mcpServers`、`tokenTotal`、`permissionPolicy`、`accountKey` を除き、`state` と `pendingApproval` を足す。`accountKey` は個人情報由来なのでログに出さない。

JSON としては読めても形が合わない記録（`turns` が配列でない、`id` がファイル名と違う、`permissionMode` が知らない値、型違い）と一覧は、壊れた JSON と同じく `.corrupt-<時刻>` に退避して知らせ、残りのタスクで起動を続ける（新版）。一覧に使えない ID が混じっていたら、一覧を退避してから使える ID だけで書き直す。

### 3.4.1 AG タスク（新版のみ）

`agy-tasks/<id>.json`。AGY 自身が持つ会話とは別に、画面表示とローカル履歴検索用のターン、および再開に要る ID を保存する:

```ts
{ id, title, workspace, model: string|null /* null は AGY の既定 */,
  custom? /* `custom:<id>` で動くタスク。model は指揮役 */,
  mode: "default"|"accept-edits"|"auto"|"full-access"|"plan",
  instructions /* チームがリーダーに足す指示 */, mcpServers /* ACP の形。headers は空にして保存する */,
  sessionId /* AGY の会話 ID */, status, createdAt, updatedAt, archived, pinned,
  usage?: {used, size}, team?: {id, role:"leader"}, turns: Turn[] }
```

一覧で送る形は `turns`・`instructions`・`mcpServers` を除き、`state`（`running`|`idle`）と `pendingApproval` を足す。旧版にはないので移行の対象外。

### 3.5 `codex-home/`

同梱 Codex の `CODEX_HOME`。子プロセスには環境変数の `CODEX_*`、`OPENAI_*`、`CHATGPT_*` を渡さない。

| 中身 | 内容 |
|---|---|
| `config.toml` | Agent Desk が毎回書く（`cli_auth_credentials_store = "file"`） |
| 認証ファイル | 上の指定により Codex がこのフォルダに保存する（**認証情報**） |
| Codex のスレッド記録 | Codex 自身が書く。GP タスクの `sessionId` の再開に必要 |
| `work-state/` | 作業用 app-server の `sqlite_home` と `log/`（再起動後も残す） |
| `runtime-state/<uuid>/` | 画像生成用 app-server の使い捨て |
| `empty-cwd/`、`image-instructions.txt`、`generated_images/<threadId>/` | 画像生成の作業用 |

### 3.6 CL タスク

`terminals.json`:

```ts
{ defaults: {model, effort, custom?},
  terminals: [{ id, workspace, title, renamed, sessionId, transcriptPath, createdAt, updatedAt, archived, pinned?,
    model: string|null, effort: string|null, custom? /* 新版のみ。`custom:<id>`。model は指揮役 */, team?: {id, role, childId?}, codeMode?,
    score?, responseScores? }] }
```

形の合わない記録（`id`・`workspace` が文字列でないなど）は読み飛ばし、次の保存で消える前に元の一覧の写しを `terminals.broken-<時刻>.json` に残して知らせる（新版。一覧ごと読めないときは同じ名前へ退避する）。

**会話の本体は持っていない。** Claude Code の記録 `~/.claude/projects/*/<sessionId>.jsonl`（`CLAUDE_CONFIG_DIR` があればその下）を読む。取り込みでコピーは不要。

### 3.7 画面を持たない Claude の記録（`claude-runner.js:150-181, 222-233`）

`<dir>/<id>.json`: `{id, sessionId, workspace, model, effort, args, started, modelInUse, createdAt, updatedAt, turns /* 60 件まで */, score?, forkFrom?}`。`dir` は `team-agents/`（チームの子）、`task-preset-agents/`、`side-chat-agents/`、`subagent-agents/`。

### 3.8 チーム

`teams.json` は `{version:1, teams: Team[]}`（`teams-store.js`）。

```ts
Team = { id, secret /* MCP の認証。取り込むなら作り直す */, workspace, leaderId,
  leaderKind: "terminal"|"thread"|"codex"|"agy",   // 無ければ terminal。知らない値のチームは読まない。agy は新版のみ
  config /* agentTeams と同じ形。toolMode が無ければ native、personalizeMode が無ければ all */,
  createdAt, updatedAt, seq,
  children: Child[], queue /* リーダーに届ける報告 */, asks /* 利用者への質問 */,
  leaderSwitchPending?, leaderSwitchError? /* 手動リーダー切り替えの中断状態 */,
  scoreMembers?, claudeAuthConsent?, stopped?, stopVersion?,
  execution? /* eco。取り込まない */, observer?, observerOutbox? /* 対象外 */ }
Child = { id, name, title, provider, model, effort: string|null,   // 古い保存の tier は読み飛ばさず残すだけで使わない
  tag? /* 新版のみ。起動したときの役割（config.models の tag）。ハーネスは毎回 config から引く */,
  kind: "thread"|"agent"|"codex",   // これ以外（昔の端末の子）は読み込みで捨てる
  folder? /* 新版のみ。リーダーが spawn の folder で渡した、子ごとの作業フォルダー（正規化した絶対パス）。無ければ team.workspace */,
  taskId: string|null, createdAt, updatedAt, closed, awaiting,
  pending: [], followups: [], reports: [], tools?, resumed? }
```

- 読み込みでは `queue` から `kind:"approval"` を落とす。
- `folder` は子の作業フォルダー（cwd）で、子の起動（どの種類でも、タスク・Codex・Claude/AGY のセッション）、`send`、閉じた子・再起動後の再開、画像サーバーの許可、プリセットの守り（そのフォルダーで走るプリセットと子が重ならないようにする）に使う。子はどの種類も全権で動く（自前は full-access、Codex は danger-full-access、Claude は bypassPermissions）ので、このフォルダーで隔離はしない。フィールドの無い古い記録はチームのフォルダーで動く。
- 保存では、リーダーに渡している途中の報告を `resent:true` を付けて `queue` の先頭に戻して書く。
- 上は要点だけ。チームを移すときは `teams.js` の `create` / `spawn` 周辺と `teams-store.js` を読み直して項目を確定する。
- `teams/<teamId>/`: `mcp.json`、`leader.md`、`<childId>.md`（子への指示）、`<childId>-image-mcp.json`、`report-<id>.md`（子の報告の全文）。履歴として価値があるのは `report-*.md`。
- `claude-auth-consent.json`: `{version:1, accepted}`。**同意の記録は取り込まない。** Claude の認証と課金の形は新版で確かめ直して同意を取る。

### 3.9 `side-chats.json`

`{chats: {"<kind>:<id>": {kind, id, targetId, cursor, copy, asked, createdAt, copiedWhileRunning?}}}`。`targetId` はサイドチャット側の内部タスク（`thread`、および新版の `team` は隠れた通常タスク、Codex のタスク、または CL・AG 用の `side-chat-agents/` の記録）。`team` の `id` はチームの ID で、チームを削除するとこの項目と隠れたタスクも消える。

### 3.10 `task-presets/`

```ts
state.json = { version: 1, runs: Run[], held: ["<kind>:<id>"] }
Run = { id, requestId, fingerprint, source, sourceSession, sourceModel, kind: "delegate"|"review", title, workspace,
  model, effort, permissionMode, browser, instruction, checks, reviewMode?,
  phase: "preparing"|"running"|"verifying"|"stopping"|"completed"|"needs-attention"|"stopped",
  createdAt, updatedAt, report, sourceGone, preparePrompt, parentTurnIds, parentTurnId, parentReport, brief,
  snapshotUnavailable?, diffUnavailable?, warning?, baseline, record, contract,
  worker: {kind: "thread"|"claude", id}, score, result, verification, changedFiles, patch, originalPatch?,
  replying?, delivery*, error?, cancelled?, lastRetryKey?, unbriefed? }
```

- `unbriefed`: 担当が最初のメッセージ（依頼文 brief を含む）をまだ受け取っていない。最初の送信が会話の始まる前に失敗した run で真のまま残り、再開・返信ではその最初のメッセージから送り直す。無い（古い run）ときは受け取り済みとみなす。

- `runs/<id>/`: `instructions.md`、`report.md`、`verification.json`、`changes.patch`。`patch` などは絶対パスで持つので、コピーするなら書き換える。
- `snapshots/`: 差分を取るための git のスナップショット。`verification/`: `execution.js` の作業場所。どちらも取り込み不要。

### 3.11 `dsh-home/`

- `.credentials.yaml`（`credentials.js`。書くときは `<file>.lock` で排他）:
  ```yaml
  version: 1
  refs:            # ANTHROPIC_API_KEY / ANTHROPIC_ADMIN_KEY / DEEPSEEK_API_KEY / OPENCODE_API_KEY / COMMAND_CODE_API_KEY / LOCAL_LLM_API_KEY
  records:
    agent-desk/chatgpt-siwc:  { kind: grant, payload: { access_token, subject, email, scopes, expires_at, … } }
    agent-desk/chatgpt-registration: …
    agent-desk/chatgpt-host: …
    llm-pi-ai/openai-codex: …   # 昔の形式
  ```
- スキルの場所（優先順。数字は dsh の rank）。取り込みが要るのは home の中の `dsh-home/skills/` だけ。ほかは home の外にあるので、新版も同じ場所を読めばよい。
  1. プロジェクト: `.dsh/skills`、`.agents/skills`
  2. プロジェクト: `.codex/skills`（210）、`.claude/skills`（211）
  3. 利用者: `<home>/dsh-home/skills`、`~/.agents/skills`
  4. 利用者: `~/.codex/skills`（510）、`~/.claude/skills`（511）
  5. dsh の同梱スキル
- `AGENTS.md`（任意）: 利用者全体向けの指示。dsh は `$DSH_HOME/AGENTS.md`、`~/.agents/AGENTS.md`（`DSH_AGENTS_HOME` で変更可）の順に読み、続けてプロジェクトの指示ファイルを読む（[features.md](features.md) の 3 章）。
- `sessions/<cwd を符号化した名前>/<sessionId>/session.v4.jsonl.zstd`: zstd フレームを連結した JSON Lines。使用量の集計とサブエージェントの表示が読む。

### 3.12 使用量などの小さなファイル

| ファイル | 形 |
|---|---|
| `usage-history.json` | `{version, pricing /* 価格表の指紋 */, files: {<ログのキー>: {size, mtimeMs, offset?, days: {<日>: {<モデル>: {requests, input, output, cacheRead, cacheWrite, cost, unpriced, …}}}, base?}}}` |
| `claude-cost.json` | `{fingerprint, source: "admin"\|"api", fetchedAt, days}`、または `{}` |
| `claude-limits.json` | 画面の `ClaudeLimits` と同じ形（チームの `claude -p` が最後に報告した値） |
| `skill-translations.json` | `{<説明文のキー>: <訳>}` |
| `siwc-models.json` | `{identity, definitions, ceilings, fetchedAt}` |
| `catalog.json` | `{models, effortsByModel, updatedAt, signature}` |
| `opencode-go-definitions.json` | `{format:2, groups, checkedAt, requested, unlisted, lastAdded}` |
| `command-code-models.json` | `{models, skipped, checkedAt}` |
| `equivalent-pricing.json` | `{version:1, checkedAt, entries}` |
| `remote.json` | `{token /* 48 hex */}` |
| `subagent-bridge.json` | `{secret}` |
| `chrome-tool.json` | ブラウザーの接続状態。新版は `{product,profile,pid,token,headless,port,endpoint}`。古いポート番号だけでは再接続しない |

### 3.13 home の外

| 場所 | 使う機能 |
|---|---|
| `~/.claude/`（`CLAUDE_CONFIG_DIR`） | CL の会話の表示、状態の判定（`sessions/<pid>.json`）、会話履歴ツール、スキル。**Claude Code の認証情報は読まない・写さない** |
| `~/.claude.json` | Code Mode の同意の有無の確認（`claude-code-mode.js`） |
| 上のスキルの場所 | スキル |
| 各プロジェクトのフォルダ | 作業対象 |

環境変数 `AGENT_DESK_GPT_CACHE_DIAGNOSTICS` を指定すると、そのフォルダに `gpt-cache-<pid>-<乱数>.jsonl` を書く（調査用。取り込み不要）。

## 4. 取り込みで決めること

### 4.1 `my-pc/` とパス

「プロジェクトなし」のタスクは `workspace` が `<旧 home>/my-pc`。そのまま使うと、新版のエージェントが**旧版のデータフォルダへ書き込む**。取り込みでは新 home の `my-pc/` へコピーして、次のパスを書き換える: タスク記録の `workspace`、`settings` の `lastWorkspace`、`projectNames` と `projectColors` のキー。

ただし Claude Code と Codex の会話は作業フォルダに結び付くので、パスを変えると `my-pc` の CL / GP タスクは再開できないことがある（実装時に確かめる）。再開できないものは、履歴の表示だけにして利用者に知らせる。

### 4.2 認証情報

- `dsh-home/.credentials.yaml`、`codex-home/` の認証ファイル、`chrome-tool-profile/` は**黙って写さない**。利用者が明示して選んだときだけ取り込むか、新版で入れ直す・ログインし直す形にする。
- ChatGPT（SIWC）の認可は、更新のたびに token が入れ替わる方式だと、旧版と新版を並行して使ううちに片方がログアウトする可能性がある（旧版の更新処理は `siwc-client.js`。実装時に確かめる）。**初期方針は「新版でログインし直す」を勧める。**
- `codex-home/` を写さないと、GP タスクの会話は表示できる（`codex-tasks/<id>.json` の `turns`）が、Codex のスレッドとしては再開できない。
- 取り込みの途中経過やエラーに、鍵・token・メールアドレスを出さない。

### 4.3 過去の使用量

使用量画面の「このPCの記録」は dsh のセッションログと `usage-history.json` から作る。あとから dsh のログが消えた分は、このキャッシュの値だけが残る（`usage-history.js` の `#load`）。過去の合計を引き継ぐなら `usage-history.json` の日別の値を、読み取り専用の「旧版の分」として取り込む。dsh のログの読み直しは作らなくてよい。

### 4.4 通常タスクの再開

dsh のセッションは新版のエージェントでは再開できない。取り込んだタスクは会話を表示し、次に送るときに会話の要約を新しいセッションへ渡す。旧版が権限モードを切り替えるときと同じやり方（`threads.js` の `carryoverText`。24000 字まで）が使える。利用者には「要約を引き継いで続ける」ことを知らせる。

`claude-instructions.md` は `customInstructionItems` から作り直せるが、旧版で `settings.json` が OS の異常終了で壊れた場合には、このファイルに指示の本文が残ることがある。取り込みで `customInstructionItems` が空なら、利用者に確認材料として示せる（自動で取り込まない）。

### 4.5 手順の約束

1. 旧版が止まっていることを確かめる。
2. 旧 home は読むだけ。書き込み、移動、削除、退避をしない。
3. 新 home に同じ ID のものがあれば上書きしない（何度実行しても安全にする）。
4. 取り込めなかった項目は、件数と理由を利用者に示す（黙って落とさない）。
5. 保存済みのモデル指定が新版で使えなくても、**別のモデルや課金経路へ自動で置き換えない**。選び直しを求める。

## 5. ブラウザー側の保存

画面（`web/`）はそのまま使うので、キーも同じ。サーバーのデータではないので取り込み対象外。

| 保存先 | キー |
|---|---|
| localStorage | `agentdesk.sidebar.collapsed`、`agent-desk.skill-button`、`agent-desk.terminal-mode`、`agent-desk-remote-token`、`agent-desk-subagent-panel`、`agent-desk-team-panel`、`agent-desk-models-seen` |
| sessionStorage | `agent-desk-token`、`agent-desk-route`、`agent-desk-queued`、`agent-desk-chunk-reload`、`agent-desk-pending-create-intents` |

ブラウザーの保存はオリジン（ポートを含む）ごとなので、新版が旧版と別のポートを使えば混ざらない。同じポートにすると、旧版の送信待ちが新版に送られ得る。**新版の既定ポートは 47130 と別にする**ことを勧める。
