# ad-provider-chat

OpenAI 互換の Chat Completions（SSE）を使う `ad_core::Provider`。DeepSeek、ローカル LLM、OpenCode Go、Command Code と、その他の互換エンドポイントに使う。1 つの `ChatProvider` が 1 つの接続先を受け持つ。

```rust
use ad_provider_chat::{ApiKey, ChatProvider, presets};

// キーは要求のたびに読むので、実行中に保存したキーは次の要求から使われる。
let deepseek = ChatProvider::new(presets::deepseek(), ApiKey::resolver(move || store.get("DEEPSEEK_API_KEY")))?;
let local = ChatProvider::new(presets::local_llm("http://localhost:11434/v1"), ApiKey::none())?;
```

| プリセット | `ModelRef::provider` | 要点 |
|---|---|---|
| `deepseek()` | `deepseek` | `thinking` で思考モードを切り替え、過去の `reasoning_content` を送り返す |
| `local_llm(url)` | `local-llm` | キーなし可。`reasoning_effort` と画像は、`models` に設定したモデルだけに送る。再試行は 2 回 |
| `opencode_go()` | `opencode-go` | `x-opencode-session` に `session_id` を入れる。モデルごとの方言を内蔵 |
| `command_code(zdr)` | `command-code` | `zdr` で `x-cmd-zdr: 1`。画像は DeepSeek の 2 モデルだけ |
| `openai_compatible(id, name, url)` | 任意 | 素の方言 |

`ChatConfig` は保存できる形（serde）で、キーなどの秘密は入らない（`headers` にも入れない）。違いは `compat`（接続先の既定）と `models`（モデル id ごとの上書き）で表す。ローカルのモデルで `reasoning_effort` を使うときは `config.models.insert(id, presets::reasoning_effort_model())`。ローカルの URL が Strata（`http://127.0.0.1:47831/v1`）のときは、旧版と同じく対象モデルに最初から設定する。

OpenCode Go と Command Code には、Messages・Responses などの別の API を使うモデルもある。それらはこのクレートでは扱わない。モデルの一覧・コンテキスト長・料金・選べる推論レベルは呼び出し側のカタログが持つ。ローカル LLM のモデル一覧だけは `local::discover_models` で取得できる。

ローカル LLM の生成速度は、応答の `timings.predicted_per_second`（llama.cpp・Strata）を優先する。実測値がなければ受信側の推定値を `≈` 付きで表示する。モデル一覧の `owned_by` が `llamacpp` または `llama.cpp` なら、タスクの要求で `timings_per_token: true` を送り生成中も実測値を使う。以前の保存済み接続ではモデル一覧を再取得すると有効になる。Strata は通常の最終チャンクの値を使う。

## 推論レベル（`ModelRef::reasoning`）

- `None`: 推論に関するパラメーターを何も送らず、サーバーの既定に任せる。
- `"off"`: 思考を止める指定を送る（`thinking: disabled`、`enable_thinking: false`、`effort_map["off"]` の値）。
- それ以外: レベル名か、`effort_map` で対応づけた値を送る。`effort_map` で `null` のレベルは、送る前にエラーにする（勝手に別のレベルにしない。旧版も同じ）。
- 推論のパラメーターを送らない設定のモデルでは、指定を無視する。

## 呼び出し側が前提にしてよいこと

- ストリームは `Start` で始まり、`Done` か `Error` が 1 回で終わる。送信前の誤り（別プロバイダーのモデル、キーがない、未対応の推論レベル）は `stream()` が `Err` を返す。
- 中断すると直ちに `stop_reason: Aborted` の `Error` が届き、届いた分の内容が入る。ストリームを drop しても接続は閉じる。
- 読めない・途中で切れたツール引数は `Value::String` のままにする（途中までの引数でツールを動かさない）。出力上限で終わった応答（`Length`）にもツール呼び出しが残ることがある。
- 本文が Qwen 形式の呼び出し（`<tool_call><function=名前>…</tool_call>`）で終わり、サーバーが呼び出しにしなかったときは、本文はそのままにして呼び出しを足す（`ToolUse`）。Strata は渡したツールにない名前の呼び出しを本文で返す。次の要求では、その部分を本文から外して呼び出しとして送る。
- 次の要求を作るとき、失敗・中断した応答は送らない。結果のないツール呼び出しには `No result provided` を補う。**ツール結果は、呼び出した応答の直後に置く**（間にユーザーの指示が入ると、後ろの結果は対応なしとして捨てる）。
- 別のモデルが書いた思考は、本文として送る。同じモデルの思考は、受け取ったフィールド名（`provider_state.reasoning_field`）で送り返す。`compat.reasoning_replay_chars` があるときは、末尾のその文字数を文の頭（なければ単語の頭）から送り、同じ要求の中で前と同じになった思考は送らない。
- サーバーが要求と違うモデル名を返したときは `provider_state.response_model` に残す。
- `StreamOptions::extra` は本文に上書きで足す。`model`・`messages`・`stream` は変えられない。
- `max_tokens` は `options.max_tokens`（なければ `max_output`）を、会話の概算がコンテキストに収まる値まで下げる。下限は 1024（本当にあふれているときは、サーバーが超過エラーを返せるようにする）。

## 失敗の扱い

- 再試行するのは、応答の中身をまだ 1 つも渡していないときだけ。対象は接続の失敗、無通信、HTTP 408・409・429・5xx（`x-should-retry` が優先）、`finish_reason` の前に切れたストリーム、空の応答、一時的なストリーム内エラー。利用枠や残高の上限と、コンテキスト超過は再試行しない。`retry-after` が 60 秒を超えるときも再試行しない。
- 呼び出し側（エージェントループ）にも再試行があると回数が掛け合わさる。`retry.require_retry_after = true`（既定は `false`）にすると、`retry-after` / `retry-after-ms` が付いた失敗だけをここで再試行し、それ以外は呼び出し側に任せる。全部任せるなら `retry.max_retries = 0`。
- 無通信の上限は既定 300 秒。受信した 1 バイトごとに測り直すので、DeepSeek が順番待ち中に送る `: keep-alive` でも延びる。`finish_reason` を受けた後は 10 秒で完了とみなす。
- `AssistantMessage::error` は `<名前>: HTTP <status>: <理由>` の形。コンテキスト超過は `context_length_exceeded: ` で始まる。判定には `is_context_overflow`、`is_retryable`、`kind_of` が使える。エラー文に API キーがそのまま含まれるときは `***` に置き換える。

## 送るもの

本文は Chat Completions の標準の項目と、設定した推論のパラメーターだけ。ヘッダーは `content-type`・`accept`・`user-agent`（`agent-desk/<版>`）・`authorization` と、設定したものだけ。セッションログ、プラグイン一覧、利用者 ID は送らない（`tests/wire.rs` の `deepseek_request_and_reply` が項目を固定している）。このテストが失敗したら項目を足して通さず、送られる中身を確かめて利用者に知らせる。

リダイレクトはたどらない（キーと会話を設定外の宛先へ送らない）。ループバックの接続先にはプロキシを使わない。

## 旧版との違い

- DeepSeek は、旧版では dsh 内蔵のアダプターで Anthropic 互換の Messages API（プロバイダー id `deepseek-official`）を使っていた。新版は Chat Completions で、id は `deepseek`。
- キーのないローカルサーバーには `authorization` を送らない（旧版はライブラリの都合で `Bearer local` を送っていた）。
- 推論レベルが未指定なら何も送らない（旧版が使っていた pi-ai は、DeepSeek 形式で未指定を「思考なし」として送る）。

## 出典

履歴の変換規則、モデルごとの方言の表（`presets.rs`、pi-ai 1.5.2 のモデルデータ）、超過・再試行を判別する文言は、pi-ai（MIT、Mario Zechner / Earendil）を参考に書き直した。

## テスト

`cargo test -p ad-provider-chat`。127.0.0.1 の偽サーバー（`tests/support`）だけを使い、実 API には接続しない。
