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

- **一覧の更新**: このクレートは自分からは取得しません。`refresh_chatgpt`（ログイン後）、`refresh_opencode_go`（キー設定後）、`refresh_command_code` を呼びます。旧版は 6 時間ごとに読み直していました（`fetched_at` で判断できます）。失敗すると前回の一覧が残ります。
- **ChatGPT のログイン**: `factory.chatgpt_auth()` を使います。`ChatGptAuth` を別に作らないでください。
- **後始末**: 作業を閉じたら `factory.close_session(id)`、ログアウトと終了時は `factory.close_connections()`。
- **アカウント画面**: `accounts_view(..)` が protocol.md の `accounts` の形を返します（`codex` を除く。`openai` は新版で追加した項目）。
- **ローカル LLM**: `local_llm::connect`（一覧を取得できた場合だけ保存）と `local_llm::remove`（キーも消す）。`connect` の結果の `forgot_key` が true なら、保存済みのキーを消したことを画面で伝え、必要なら新しいキーを入れてもらいます。

## 設定（`settings.json`）

- 旧版と同じキー名です。知らないキーは残して書き戻します。
- 新版にない機能のキー（PTC、TM の観測者、削除済みの機能）は読み飛ばし、次の保存で消えます。`customInstructions`、`subagentModels`、`favoriteSkills` の中身は、旧版と同じ移行をしてから消します。`deepseek-official` は `deepseek` と読みます。
- 保存は、一時ファイルに書いて fsync してから rename します。
- 壊れたファイルは上書きしません。`settings.json.corrupt-<時刻>` に退避してから既定値で起動し、`Recovery` を返します。一部の値だけが読めない場合は、そのキーだけ既定値にします。退避に失敗した場合と、権限などで読めない場合はエラーです。
- 画面からの変更は `update(patch)`（検査とエラー文は旧版と同じ）、アプリ自身の変更は `mutate(..)` を使います。書き手は 1 つの `SettingsStore` です。

## 認証情報（`credentials.json`）

- API キーと ChatGPT のログインを保存します（暗号化はしません）。Windows では継承を切り、利用者本人と SYSTEM だけがアクセスできる DACL を、中身を書く前の一時ファイルに設定します。Unix では 0600 です。
- 毎回ファイルを読むので、キーの変更は次の要求から効きます。エラー文にはファイルの中身を含めません。
- 壊れたファイルは上書きせず、読み書きをエラーにします。`set_aside_corrupt()` は利用者が頼んだ場合だけ呼びます。
- `CredentialStore`（ad-provider-openai）を実装しています。トークン更新はプロセス間のロックで直列化します。
- **ローカル LLM のキーは、入力した接続先（scheme・ホスト・ポートが同じもの。パスは違ってよい）にだけ送ります**（旧版と違う点）。接続先と一緒に保存し（`set_local_llm_key`）、取り出せるのは `local_llm_key(接続先)` だけです（`api_key` は返しません）。`settings.update` や設定の取り込みで接続先が変わっても、古いキーは送りません。`local_llm::connect` で別の接続先を保存すると、古いキーは消します。接続に失敗した場合は、今の接続先とキーが残ります。

## 旧版からの取り込み（`legacy`）

**利用者がはっきり頼んだ場合だけ呼びます。** 起動時や、キーがないという理由で呼ばないでください。旧データフォルダは読むだけです。

- `import_credentials`: こちらに未設定の API キーだけを写します。ローカル LLM のキーは、旧版の設定にある接続先と一緒に写します（接続先がわからなければ写しません）。ChatGPT のログインは写しません。更新のたびに refresh token が入れ替わるので、2 つのアプリで共有すると互いにログアウトさせるためです。
- `read_settings`: 新版の形に直して返すだけで、保存しません。旧版の `my-pc` を指すパスは新版の `my-pc` に書き換えます。**`my-pc` 内のファイルのコピーは呼ぶ側の仕事です。**
- `claude_instructions_file`: 旧版の `claude-instructions.md` を読みます。画面に見せるためのもので、自動では取り込みません。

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
- `contextLimits` は ChatGPT と Claude に適用します。小さくした場合は `max_output` も合わせて下げます。
- 料金は `ModelInfo::cost_usd` で計算します。サブスクの経路では API 換算の参考値です（`billing()` で区別します）。DeepSeek は時間帯で単価が変わり、時刻が不明なら高い方を使います。
- 同梱データは `node tools/generate-data.mjs <旧版のフォルダ>` で作り直します（旧版は読むだけ）。出典は `NOTICE.md`。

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
CARGO_TARGET_DIR=target/<自分の名前> cargo test -p ad-config -j 4
```

テストは一時フォルダと 127.0.0.1 の偽サーバーだけを使います（`Endpoints::loopback`・`ProviderEndpoints::loopback`）。
