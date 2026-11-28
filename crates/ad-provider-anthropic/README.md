# ad-provider-anthropic

Anthropic Messages API（ストリーミング SSE）を使う `ad_core::Provider`。認証は API キー（`x-api-key`）だけ。Claude のサブスクリプション（OAuth）のトークンは Claude Code のものなので使わない。

```rust
use ad_provider_anthropic::{AnthropicConfig, AnthropicProvider};

let mut config = AnthropicConfig::new(api_key);
config.workspace_id = workspace_id; // 必要なキーだけ
let provider = AnthropicProvider::new(config)?;
```

`ModelRef::provider` が `provider_id`（既定 `anthropic`）と違うモデルは、`stream()` が `Err` を返す（別のキーに課金しないため）。`AnthropicConfig` の `Debug` はキーとヘッダーの値を伏せる。

## 設定

| 項目 | 既定 | 内容 |
|---|---|---|
| `base_url` | `https://api.anthropic.com` | 末尾の `/v1` はあってもなくてもよい |
| `api_version` | `2023-06-01` | 旧版の SDK が送っていた版で、互換ゲートウェイも受け付ける。`2026-10-21` はすべてのモデルで `temperature` などのサンプリング指定を拒否するので、移るときは別の変更にする |
| `workspace_id` | なし | `anthropic-workspace-id`。ワークスペースが 1 つに決まらないキーで必要 |
| `headers` | なし | 追加のヘッダー。`anthropic-beta` の値は、要求に必要な値の後ろに足す |
| `first_party` | `None` | `None` はホストが `api.anthropic.com` のときだけ真 |
| `allow_empty_signature` | `false` | 署名のない思考を返す互換エンドポイント向けに、空の署名の `thinking` として送り返す |
| `cache_retention` | `Short` | `None` / `Short`（5 分）/ `Long`（1 時間。書き込みが高い） |
| `retry` | 5 回、500 ms〜10 秒 | `retry-after` に従うのは 60 秒まで |
| `idle_timeout` | 300 秒 | 無通信の上限（旧版の Claude API 経路と同じ） |

`first_party` が真のときだけ送るのは、互換エンドポイントが受け付けるとは限らない次の項目。

- ツールの `eager_input_streaming`（ないと、API は引数が 1 つそろうまで送らないので、大きなファイルを書くと止まって見える）
- メッセージ単位の effort
- 思考ブロックの `block_binding`（`drop_block`）

## モデルの能力

`ModelRef` には能力の項目がないので、モデル id から推定する（`model_caps`。表は旧版が使っていた pi-ai のモデル一覧に合わせた）。解析できない id は、budget 型の未知のモデルとして扱う。互換エンドポイントでは `extra.thinking_style` で上書きできる。**新しいモデルを足すときは `models.rs` の表を確かめる。**

## 推論レベル（`ModelRef::reasoning`）

`off`・`none`・`disabled` は「明示的に切る」で、指定なし（`None`）とは区別する。

| 場合 | 送るもの |
|---|---|
| メッセージ単位の effort（`first_party` で、Opus 5 以降、Sonnet / Haiku 5.5 以降、Fable 5.1） | 下の説明を参照。指定なしは `high`、明示的に切ると `low`（これらのモデルは常に思考する） |
| レベル指定あり・adaptive 型 | `thinking: {type: "adaptive"}` と `output_config.effort` |
| レベル指定あり・budget 型 | `thinking: {type: "enabled", budget_tokens}`。`minimal` 1024、`low` 2048、`medium` 8192、`high` 以上 16384 |
| 指定なしか切る指定で、思考を止められる既知のモデル | `thinking: {type: "disabled"}` |
| 切る指定で、思考を止められない adaptive 型 | `thinking` は送らず `output_config.effort: "low"`（既定のままだと高くつく側になる） |
| それ以外（指定なしで止められないモデル、未知のモデル） | 何も送らない |

- `minimal` は API にないので `low` として送る。ほかの名前はそのまま送り、モデルが対応していなければ API のエラーになる（勝手に別のレベルにしない）。budget 型の知らない名前は、送る前にエラーにする。
- budget は要求した出力に上乗せする（`max_output` とコンテキスト長の範囲で）。回答用に 1024 を残すと budget が 1024 未満になる場合は、思考を切って警告をログに出す。
- `temperature` は、思考が有効でなく、モデルが受け付けるときだけ送る。

**メッセージ単位の effort**: 最上位の `output_config.effort` は `high` に固定し、実際の値は `{"role":"system","content":[],"output_config":{"effort":…}}` として、過去の各応答の前と末尾に入れる。途中でレベルを変えてもプロンプトキャッシュが残る。各応答の値は `provider_state.effort` に残して次の要求で同じ位置に再現するので、**保存するときは `provider_state` を落とさない**。

## 思考の受け渡し

- 思考は `ContentBlock::Thinking { text, signature }`。`redacted_thinking` は `text` が `[Reasoning redacted]`、`signature` が `redacted:<data>`（`REDACTED_SIGNATURE_PREFIX`。本物の署名は base64 で `:` を含まない）。
- 送り返すのは、同じプロバイダーの同じモデルが書いたものだけ。署名付きはそのまま送り、本文が空でも残す。署名がないものは本文テキストにする（`allow_empty_signature` なら空の署名の `thinking`）。別のモデルの思考は本文テキストにし、redacted は捨てる。
- 対応するモデルには、前の履歴が変わった思考ブロックを拒否せず捨てるように頼む（`drop_block`）。
- それでも `Invalid `signature` in `thinking` block` の 400 になったら、履歴の思考をすべて外して 1 回だけ送り直す。

## 履歴の変換

- `Error`・`Aborted` の応答は送らない。
- 呼び出しのないツール結果は捨て、結果のない呼び出しには `No result provided` を補う。1 回分の結果は 1 つの user メッセージにまとめる。**ツール結果は、呼び出した応答の直後に置く**（間にユーザーの指示が入ると、後ろの結果は対応なしになる）。
- ツール呼び出しの id は、64 文字以内の英数字・`_`・`-` に直す。長すぎるものはハッシュ（FNV-1a。ビルドが変わっても同じ値）を付ける。
- 空のテキストは省く。画像に対応しないモデルには代わりの文言を送る。空のツール結果は `(no output)`、画像だけの結果には `(see attached image)` を添える。
- オブジェクトでないツール引数（別のプロバイダーが残した、読めない文字列など）は `{"INVALID_JSON": 元の文字列}` にして送る。
- `input_schema` は最上位の `oneOf`・`anyOf`・`allOf` を除き、`type: "object"` と `properties` を保証する。
- 同じ履歴は毎回同じ内容に変換する（キャッシュは前方一致で効く）。

## プロンプトキャッシュと上限

- `cache_control` は 3 か所に付ける: システムプロンプト、最後のツール定義、末尾の user メッセージの最後のブロック（pi-ai と同じ）。
- `max_tokens` は `options.max_tokens`（`max_output` が上限）、なければ `max_output`、どちらもなければ 8192。会話の概算がコンテキストに収まる値まで下げる。下限は 1024（本当にあふれているときは、API が超過エラーを返せるようにする）。
- `Usage::input` はキャッシュ分を含まない。読み書きは `cache_read`・`cache_write` に入る。`reasoning` は `output` の内数。

## 呼び出し側が前提にしてよいこと

- 送信前の誤り（別プロバイダーのモデル、キーがない、送るメッセージがない、不正な `extra`）は `stream()` が `Err` を返す。それ以降はストリームで通知し、最後は `Done` か `Error` が 1 回。API が応答を返し始めると `Start` が 1 回届く（接続の段階で失敗したときは `Error` だけ）。
- 中断すると直ちに `stop_reason: Aborted` の `Error` が届き、届いた分の内容が入る。ストリームを drop しても接続は閉じる。
- `stop_reason`: `end_turn`・`stop_sequence`・`pause_turn` は `Stop`。`model_context_window_exceeded` は、本文かツール呼び出しがあれば `Length` で、`error` に `context_length_exceeded: model_context_window_exceeded` が付く（何もなければ超過エラー）。`refusal`・`sensitive` と未知の値はエラー。
- ツールの引数は断片をつないでから厳密に読む。出力上限（`Length`）で壊れた呼び出しは取り除く。それ以外で壊れていればエラー（`malformed response: `）にする。途中までの引数でツールを動かさない。

## 失敗の扱い

- 再試行するのは、応答の中身をまだ 1 つも渡していないときだけ（`Start` は中身に数えない）。対象はレート制限、過負荷、サーバーの失敗、無通信、接続の失敗、途中で切れたストリーム、読めないイベント。`x-should-retry` があれば従う。ただし、利用枠・残高の上限とコンテキスト超過は、どの場合も再試行しない。
- 待ち時間は `retry-after-ms`、`retry-after`（秒か日付）、なければ指数バックオフ。60 秒を超える指定は待たずに失敗し、エラー文にそう書く。
- **呼び出し側（エージェントループ）にも再試行があると回数が掛け合わさる。** `retry.require_retry_after = true`（既定は `false`）にすると、`retry-after` / `retry-after-ms` が付いた失敗だけをここで再試行し、それ以外は呼び出し側に任せる。全部任せるなら `retry.max_retries = 0`。thinking の署名が合わないときに thinking ブロックを外して送り直す処理は、要求を変える修復なので、どちらの設定でも行う。
- 無通信の上限は受信のたびに測り直す（`ping` も通信に数える）。接続の上限は 30 秒。
- `AssistantMessage::error` は文字列だけなので、HTTP のエラーは `<status> <type>: <理由>`、ストリーム内のエラーは `<type>: <理由>` の形にする。文言だけで決まらない種別には接頭辞を付ける（`context_length_exceeded: `、`quota exceeded: `、`server error: ` など）。判定には `classify_error` と `is_context_overflow` を使う。
- これらの文言は、ad-agent の文字列による判定（`classify_error_text`）でも同じ扱いになるように選んだ。**変えるときは両方を確かめる。** 判定を誤らせるので、列番号などの余分な数字は入れない。
- エラー文に API キーがそのまま含まれるときは `[redacted]` に置き換える。

## 送るもの

- `fallbacks` とそのベータは送らない（利用者に知らせずモデルが替わるため。`docs/spec/features.md`）。応答に `fallback` ブロックがあれば、再試行せずエラーにする。サーバーが要求と違うモデル名を返したときは `provider_state.response_model` に残す。
- ヘッダーは `content-type`・`accept`・`user-agent`（`agent-desk-pi/<版>`）・`anthropic-version`・`x-api-key` と、必要な `anthropic-beta`・`anthropic-workspace-id`・設定した追加ヘッダー。セッションログ、プラグイン一覧、利用者 ID は送らない。`session_id` は使わない。
- リダイレクトはたどらない（キーと会話を設定外の宛先へ送らない）。ループバックの接続先にはプロキシを使わない。

## `StreamOptions::extra` と `provider_state`

| `extra` のキー | 値 |
|---|---|
| `cache_retention` | `"none"` / `"short"` / `"long"`（設定より優先） |
| `thinking_style` | `"adaptive"` / `"budget"` |
| `thinking_budget` | トークン数 |
| `thinking_display` | `"summarized"`（既定）/ `"omitted"` |
| `tool_choice` | `"auto"`・`"none"` などの文字列か、API の形のオブジェクト。ツールがあるときだけ送る |

知らないキーは無視する。`provider_state` には `response_id`、`request_id`、`effort`（メッセージ単位の effort のときだけ）、`response_model`（要求と違うときだけ）が入る。

## 出典

履歴の変換規則、`cache_control` の位置、モデルの能力の表は、pi-ai（MIT、Mario Zechner / Earendil）を参考に書き直した。

## テスト

`cargo test -p ad-provider-anthropic`。127.0.0.1 の偽サーバー（`tests/support`）だけを使い、実 API には接続しない。そのため、ベータのヘッダーが要る項目を実際の API が受け付けることは、まだ確かめていない。
