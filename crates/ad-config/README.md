# ad-config

1 つのデータフォルダについて、設定・認証情報・モデル一覧・プロバイダーの組み立てを受け持ちます。仕様は旧版（`docs/spec/`）に合わせています。

## サーバーからの使い方

```rust
let (settings, recovery) = SettingsStore::open(&home, Settings::for_new_install(&home.join("my-pc")))?;
// recovery が Some なら、recovery.message() を利用者に見せる。
let credentials = Arc::new(CredentialFile::new(&home));
let catalog = Arc::new(Catalog::new(&home));
let factory = ProviderFactory::new(credentials.clone(), catalog.clone())?; // 起動中は 1 つ

let snapshot = catalog.snapshot(&settings.get(), &Accounts::read(&credentials)?);
// snapshot.to_json() が画面の Catalog（web/src/types.ts）。
let info = snapshot.find_value(saved_value).ok_or_else(/* 別のモデルに替えずに失敗させる */)?;
let model = info.model_ref(Some(effort), &settings.get());
let provider = factory.build(&model, &settings.get())?; // 1 回の作業中は同じ Arc を使う
```

呼ぶ側が受け持つもの:

- **一覧の更新**: このクレートは自分からは取得しません。`refresh_chatgpt`（ログイン後）、`refresh_opencode_go`（キー設定後）、`refresh_command_code` を呼びます。ChatGPT の一覧の後には、`modelAutoUpdate` がオンなら `refresh_openai_prices` も呼びます。旧版は 6 時間ごとに読み直していました（`fetched_at` で判断できます）。失敗すると前回の一覧が残ります。
- **ChatGPT のログイン**: `factory.chatgpt_auth()` を使います。`ChatGptAuth` を別に作らないでください。
- **後始末**: 作業を閉じたら `factory.close_session(id)`、ログアウトと終了時は `factory.close_connections()`。
- **アカウント画面**: `accounts_view(..)` が protocol.md の `accounts` の形を返します（`codex` を除く。`openai` は新版で追加した項目）。
- **ローカル LLM**: `local_llm::connect`（一覧を取得できた場合だけ保存）と `local_llm::remove`（キーも消す）。`connect` の結果の `forgot_key` が true なら、保存済みのキーを消したことを画面で伝え、必要なら新しいキーを入れてもらいます。

## 設定（`settings.json`）

- 旧版と同じキー名です。知らないキーは残して書き戻します。
- 新版にない機能のキー（PTC、TM の観測者、削除済みの機能）は読み飛ばし、次の保存で消えます。`customInstructions`、`subagentModels`、`favoriteSkills` の中身は、旧版と同じ移行をしてから消します。`deepseek-official` は `deepseek` と読みます。
- 設定 → モデル →「表示するプロバイダー」で、Rpi の選択候補を接続先単位で絞れます。`providerVisibility` は個別の `modelVisibility` と独立し、未指定なら表示します。非表示の接続先は未接続の案内やその接続先を使うカスタムモデルも候補から外れます。Command Code の両経路は共通、Claude API と Claude Code は別です。接続・既存タスク・保存済みの選択は変更しません。
- 保存は、一時ファイルに書いて fsync してから rename します。
- 壊れたファイルは上書きしません。`settings.json.corrupt-<時刻>` に退避してから既定値で起動し、`Recovery` を返します。一部の値だけが読めない場合は、そのキーだけ既定値にします。退避に失敗した場合と、権限などで読めない場合はエラーです。
- 画面からの変更は `update(patch)`（検査とエラー文は旧版と同じ）、アプリ自身の変更は `mutate(..)` を使います。書き手は 1 つの `SettingsStore` です。

## 認証情報（`credentials.json`）

- API キーと ChatGPT のログインを保存します（暗号化はしません）。Windows では継承を切り、利用者本人と SYSTEM だけがアクセスできる DACL を、中身を書く前の一時ファイルに設定します。Unix では 0600 です。
- 毎回ファイルを読むので、キーの変更は次の要求から効きます。エラー文にはファイルの中身を含めません。
- 壊れたファイルは上書きせず、読み書きをエラーにします。`set_aside_corrupt()` は利用者が頼んだ場合だけ呼びます。
- `CredentialStore`（ad-provider-openai）を実装しています。トークン更新はプロセス間のロックで直列化します。
- **ローカル LLM のキーは、入力した接続先（scheme・ホスト・ポートが同じもの。パスは違ってよい）にだけ送ります**（旧版と違う点）。接続先と一緒に保存し（`set_local_llm_key`）、取り出せるのは `local_llm_key(接続先)` だけです（`api_key` は返しません）。`settings.update` で接続先が変わっても、古いキーは送りません。`local_llm::connect` で別の接続先を保存すると、古いキーは消します。接続に失敗した場合は、今の接続先とキーが残ります。

## モデル一覧

| プロバイダー | 出どころ | 一覧に出る条件 |
| --- | --- | --- |
| `openai-codex` | 同梱データ。ログイン中のアカウントの一覧があればそちら | 常に |
| `anthropic` | 同梱データ | 常に |
| `openai`（API キー。従量課金） | 同梱データ（画面には現行の GPT だけ） | キーがある |
| `deepseek` | 固定の 2 モデル | キーがある |
| `opencode-go` | 同梱データ。`modelAutoUpdate` がオンなら提供中の一覧で絞り、レジストリにあるモデルを足す | キーがある |
| `command-code`・`command-code-claude` | 公開の一覧（取得するまで空） | キーがある |
| `local-llm` | 設定に保存した一覧 | 接続先がある |

- ChatGPT の `max_output` は 32768 です。
- GPT-6.3 Astra の「持続」（`persistent`）は、通常タスクでは OpenAI API キー経由だけで選べます。固定の推論レベルの代わりに [Persistent reasoning](https://developers.openai.com/api/docs/guides/persistent-reasoning) を使います。GP は Codex がアカウントに提示した選択肢に従います。
- `contextLimits.models` で Rpi のモデルごとにコンテキストサイズを指定できます。キーは接続先を含むモデル値です。指定がなければ従来の ChatGPT・Claude の一括設定を引き継ぎ、`null` ならモデルの既定値に戻します。モデルの上限を超える値は上限に丸め、既定値より小さくした場合は `max_output` も制限します。
- 料金は `ModelInfo::cost_usd` で計算します。サブスクの経路では API 換算の参考値です（`billing()` で区別します）。DeepSeek は時間帯で単価が変わり、時刻が不明なら高い方を使います。
- GPT-6.3 Astra と GPT-6.2 Astra・Sol は、OpenAI API の従量課金概算と、ChatGPT・GP・Command Code の API 換算で同じ公式単価を使います。新しい回答に適用し、保存済みの換算額は再計算しません。
- 同梱の単価がない ChatGPT・GP・Command Code（chat）の OpenAI モデルは、OpenCode の公開レジストリの `openai` にある同じ ID の単価で換算します（`openai-registry-prices.json` に保存）。同梱の単価は置き換えません。長文単価などに読めない規則があるモデルや、キャッシュ単価が欠けた部分は未算定にします。レジストリは、まだ調べていないモデルが一覧に出たときか、前回から1日たったときに読みます（Command Code の一覧を読むときは、そのとき読んだものを使います）。OpenAI API の従量課金概算には使いません。
- 旧版由来の同梱データは `node tools/generate-data.mjs <旧版のフォルダ>` で作り直します（旧版は読むだけ）。出典は `NOTICE.md`。

## プロバイダーの組み立て

モデルは、`ModelRef.provider` が指す経路とその経路のキーだけを使います。キーがない場合や一覧にないモデルはエラーで、別のモデルや課金経路には替えません。

| provider | 使うクレート |
| --- | --- |
| `openai-codex` | `CodexProvider`（全体で 1 つ） |
| `openai` | `OpenAiProvider` |
| `anthropic` | ad-provider-anthropic（ワークスペース ID は設定から） |
| `deepseek`（`deepseek-official` も） | ad-provider-chat。返信の provider は `deepseek` |
| `opencode-go` | モデルの API 方式で chat / Anthropic / Responses |
| `command-code`・`command-code-claude` | chat / Anthropic。`commandCodeZdr` なら `x-cmd-zdr` |
| `local-llm` | ad-provider-chat（キーは任意） |

再試行は主に ad-agent が行います。プロバイダー内で送り直すのは、返信が始まる前に断られ、`retry-after` が付いた場合だけで、最大 2 回です（60 秒を超える指定は待たずに失敗します）。

## 開発

```sh
CARGO_TARGET_DIR=$(node scripts/target-slot.mjs <自分の名前>) cargo test -p ad-config -j 4
```

テストは一時フォルダと 127.0.0.1 の偽サーバーだけを使います（`Endpoints::loopback`・`ProviderEndpoints::loopback`）。
