# ad-provider-openai

`ad-core` の `Provider` を実装する OpenAI Responses API のクレート。旧版の GPT 経路（pi-ai の `openai-responses` と `server/siwc-*.js`、`chatgpt-login.js`）の通信を引き継ぐ。

| 型 | `ModelRef.provider` | 課金 | 通信 |
|---|---|---|---|
| `OpenAiProvider` | `openai` | API キー（従量） | HTTPS の SSE |
| `CodexProvider` | `openai-codex` | ChatGPT サブスク（公式の Sign in with ChatGPT） | セッションごとの WebSocket。使えないときは同じ宛先へ HTTP の SSE |

`provider` が違うモデルを渡すと、要求を送らずに `Err` を返す（課金経路を黙って替えないため）。

## つなぎ方

- 認証情報はこのクレートでは保存しない。呼び出し側が `auth::CredentialStore`（ChatGPT）と `auth::ApiKeySource`（API キー）を実装する。
  - refresh token は更新のたびに入れ替わる。保存先を複数のプロセスで共有するなら、`CredentialStore::lock` でプロセス間の排他を取る。
  - `save` するのは秘密の値。本人だけが読める形で保存する。
- `auth::ChatGptAuth` は保存先 1 つにつき 1 個を共有する。`CodexProvider` も 1 個を使い回す（WebSocket とプロンプトキャッシュをこの中で保つ）。タスクが終わったら `close_session`、サインアウトや終了のときは `close_connections` を呼ぶ。
- ログイン: `start_login` が返す `authorize_url()` を呼び出し側がブラウザーで開き、`finish(cancel)` で待つ。この URL は ID トークンを含むことがあるので、ログや画面の配信に流さない。サインアウトは `logout`、モデル一覧は `CodexProvider::list_models`。
- 別のアカウントへ替えるには、保存した資格情報を消してからログインする（旧版と同じく、`logout` だけでは識別情報が残り、別アカウントは拒否される）。

### `StreamOptions`

- `session_id`: プロンプトキャッシュの鍵（先頭 64 文字）と、WebSocket を保つ単位。ないと ChatGPT でも HTTP になる。
- `max_tokens`、`temperature`: API キーの経路だけで送る。ChatGPT は受け付けないので送らない。
- `extra.reasoning_efforts`: そのモデルが受ける推論レベル（`CodexModel::reasoning_efforts`）。渡すと、非対応のレベルは旧版と同じく「それ以下で最も高いもの」になる。渡さなければ、選ばれたレベルをそのまま送る。
- `extra.reasoning_summary`（`auto` など。`none` で送らない）、`extra.tool_choice`。ほかのキーは要求に入れない。

### ほかの Responses 互換サーバー（`OpenAiProvider`）

- `with_base_url`: 宛先を替える（HTTPS か、この PC の `http://127.0.0.1`）。
- `with_session_headers`: セッション id を送るヘッダー名を指定する。既定の `session_id` と `x-client-request-id` は、指定した名前に**置き換わる**（値は同じく先頭 64 文字）。
- `with_header`: 毎回の要求に固定のヘッダーを足す。
- どちらでも `authorization` は指定できない（認証情報は `ApiKeySource` からだけ）。

要求の本文は決まった項目だけで組み立てる。`fallbacks`（pi-ai の `allowedFallbackModels`）のような、別のモデルに答えさせる指定は送らない。

## 再試行と時間切れ

- 再試行は主に呼び出し側（`ad-agent`）が行う。旧版の GPT 経路と同じにするには、ChatGPT では 8 回・1〜30 秒・ゆらぎ 0.2 を設定する。
- このクレートが自分で再送するのは、**返答が始まる前に断られ（HTTP のエラー status か、WebSocket の最初の `error`）、`retry-after` / `retry-after-ms` が付いた、再試行できる失敗**だけ。指定された時間を待ち、最大 2 回送る（`RetryPolicy`。`none()` で無効）。60 秒を超える指定は待たずに失敗を返す。
  - このため、毎回 `retry-after` が付く場合の要求は、最悪で (1 + 呼び出し側の回数) × 3 回になる。
  - 60 秒を超える指定で返した失敗は、文章だけで判定すると「再試行できる」になる。待ち時間を尊重するには、`error_info(..).retry_after_ms` を見る。
- ほかの失敗は `Error` を返して終わる。途中まで流した内容は、呼び出し側が捨ててから送り直す。
- 再送とは別に、旧版と同じく同じ要求を送り直すのは次の場合だけ（宛先と課金は同じ）。WebSocket が使えないときの HTTP への切り替えと、トークン更新後に使い回した接続が 401/403 で断ったときの、新しい接続での 1 回。
- 無通信 600 秒（`IDLE_TIMEOUT`）で打ち切る。
- ツール引数の暴走（空白の詰め物、短い並びの繰り返し）の打ち切りは、このクレートではせず、呼び出し側が行う（`ad-agent` の `argument_guard`）。引数の差分は届いた順に `ToolCallDelta` で流し、`cancel` で要求と接続を打ち切る。

## 失敗の見分け方

- `error_info(&message)` が `ErrorKind`（`ContextOverflow`、`Quota`、`RateLimit`、`Auth`、`Timeout`、`Transport` など）と `retryable`、HTTP status、`retry_after_ms` を返す。同じものは失敗メッセージの `provider_state.error` にある。
- 文章だけでも判定できる形にしてある（`classify_text`）。
- ChatGPT の利用上限（`subscription_sharing_usage_limit_exceeded`）は日本語の案内に置き換える。
- エラー文の中のトークンやキーらしい文字列は伏せる。

## 会話の送り直し

- 推論は `ContentBlock::Thinking.signature` に reasoning item の JSON（暗号化された内容を含む）をそのまま入れる。本文の item id と phase、ツール呼び出しの item id・namespace・引数の原文は `provider_state` に入れる。**どちらも書き換えずに保存する。**
- 同じプロバイダーの同じモデルへは、そのまま返す。別のモデルへは推論を本文として送り、id と namespace を外す。
- `Error`・`Aborted` で終わった応答は送らない。結果のないツール呼び出しには `No result provided` を補い、呼び出しのないツール結果は落とす。
- `ToolCall.id` は `call_id` だけ。`call_id|item_id` の形（pi の保存形式）も受け付ける。
- `Error`・`Aborted` のメッセージと、`Length` で終わったメッセージのツール呼び出しは、引数が欠けていることがあるので実行しない。

`Usage.input` は、サービスの `input_tokens` からキャッシュの読み出し（`cache_read`）と書き込み（`cache_write`）を引いた値（`ad-core` の定義どおり）。`Usage.output` は推論を含む出力で、`Usage.reasoning` はその内訳。

## 持続モード（Persistent reasoning、API キーの経路だけ）

`ModelRef.reasoning = "persistent"`（`PERSISTENT`）で、`provider: openai` の `gpt-6.3-astra`（`PERSISTENT_MODEL`）だけが対象。[公式ガイド](https://developers.openai.com/api/docs/guides/persistent-reasoning)どおり、`reasoning.experimental.persistent.deadline = "24h"`、hosted の `clock` ツール、`effort` なし、`store: false` と `reasoning.encrypted_content` で送る。要約（`summary`）は `extra.reasoning_summary` を渡したときだけ付ける。

- ChatGPT の経路、または `gpt-6.3-astra` 以外のモデルに指定すると、要求を送らずに `Err` を返す（黙って `low` などに替えない）。
- 応答の `reasoning_deadline` / `current_time_reminder` / `clock_call` / `clock_call_output` は `provider_state.timing`（`{before, item}` の配列。`before` はその項目の前にある content ブロック数）に元のまま控え、持続モードの要求のときだけ、元の順序で履歴に戻す。通常の要求には送らず、通常の応答の `provider_state` にこのキーは出ない。保存済みの値は、再送の前に項目の型を確かめる。
- 応答に新しい `reasoning_deadline` がないときは、要求の入力にあった最後のものを `provider_state.carried_deadline` に控える。自動要約でそれを含む応答が履歴から消えたときだけ、残った最初の応答の前に 1 度補う（サービスが期限を新しい 24 時間と読まないため）。
- `incomplete`（`reasoning_deadline_exceeded`）は `ErrorKind::ReasoningDeadline`（再試行不可、code も同じ）の `Error` で返す。途中までの内容は残るが、`Error` の応答は履歴に送らない。新しいユーザー発言が新しい期限を始める。期限の延長（`configuration_update`）は扱わない。
- 時計のイベントや SSE の接続維持だけが届く間は、画面に出る応答がなくても推論を待つ。通常タスクではエージェント側の無通信タイマーを併用せず、HTTP 側で 600 秒間通信が途絶えたときに打ち切る。バックグラウンド実行ではないため、アプリの終了後は継続しない。

## ChatGPT の要求で変えている点（旧版と同じ）

- `User-Agent: Agent-Desk-SIWC/0.1`。`originator`、`chatgpt-account-id`、`OpenAI-Beta` は送らない。
- ツールは namespace `agent_desk` に包み、`strict: false`（省くとサーバーが任意の引数を必須にすることがある。API キーの経路も `strict: false`）。
- system は `developer` ロール、`store: false`、毎回全履歴を送る。`previous_response_id` は使わない。
- 成功は `response.completed` だけ。
- WebSocket は、接続に 5 秒、最初のイベントに 20 秒。アイドル 35 分か接続後 55 分で作り直す。接続に失敗したら 5 分は新しい接続を作らない。トークンの更新では接続を保ち、別のアカウントやログインし直しでは作り直す。サイズ超過（1009）になった大きさ以上の要求は HTTP で送る。
- 環境変数 `AGENT_DESK_SIWC_TRANSPORT=http` で HTTP に固定する。

資格情報を送る先は `https://api.openai.com/v1` と `https://auth.openai.com` に限る。テスト用の例外は `http://127.0.0.1` だけ。WebSocket はシステムのプロキシを使わない（つながらなければ HTTP になり、HTTP はプロキシを使う）。

## まだないもの

- ChatGPT の hosted `web_search`、利用上限の残りの取得。
- 画像の縮小（旧版はモデルごとの上限に合わせて縮小していた）。呼び出し側で縮小してから渡す。
- ツールの途中追加を表す `additional_tools` などの入力項目。ツールは毎回、要求の `tools` に入れる。

## テスト

`cargo test -p ad-provider-openai`。127.0.0.1 の偽サーバー（SSE・WebSocket・認証）だけを使い、OpenAI には接続しない。**実際の OpenAI・ChatGPT に対する確認はまだしていない。**

## Web 検索（`CodexProvider::web_search`）

旧版（`server/web-search.js`、`web-search-plugin.js`）と同じく、1 回の検索を ChatGPT サブスクへの 1 回の要求で行う。

- 検索するモデル: アカウントの一覧（`list_models`、毎回読む）で表示される `gpt-6-luna`。なければ表示される最初のモデル。どちらもなければ送らずに失敗する。
- 要求: hosted ツール `{"type":"web_search"}`、`include: ["web_search_call.action.sources"]`、推論 `low`、`store: false`。セッションを付けないので HTTP の SSE で送り、このクレートの再送もしない。
- 結果: 回答の本文を要約に、`url_citation` の出典（題名つき）を先に、`web_search_call` が読んだページを後に並べる（重複は除く）。OpenAI が付ける `utm_source=openai` は外す。`web_search_call` のない応答は「検索しなかった」失敗にする。
- hosted ツールはタスク自身の要求には載せない。タスクのモデルは呼び出し側が用意する関数ツール（`ad-server` の `web_search`）を使う。こうすると、どの経路のモデルでも検索でき、`store: false` の再送で検索の項目を送り直す必要もない。
