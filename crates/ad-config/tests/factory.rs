//! Which server, path, key and body each model goes to. Everything runs against
//! a fake server on 127.0.0.1 with made-up keys.

mod support;

use std::sync::Arc;

use ad_config::catalog::{Accounts, Catalog};
use ad_config::credentials::{ApiKeyKind, CredentialFile};
use ad_config::factory::{BuildError, ProviderEndpoints, ProviderFactory};
use ad_config::settings::{LocalLlmSettings, Settings};
use ad_core::{
    AssistantMessage, CancellationToken, ContentBlock, Context, Message, ModelRef, StopReason,
    StreamEvent, StreamOptions, Usage, UserMessage,
};
use ad_provider_chat::local::LocalModel;
use ad_provider_openai::auth::{ChatGptCredential, CredentialStore as _, SIWC_PLAN_SCOPE};
use futures::StreamExt as _;
use serde_json::{Value, json};
use support::{FakeServer, Reply, Request};

fn chat_reply() -> Reply {
    let mut reply = Reply::sse(&[
        json!({"id": "c1", "choices": [{"index": 0, "delta": {"role": "assistant", "content": "ok"}, "finish_reason": null}]}),
        json!({"id": "c1", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
               "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}}),
    ]);
    reply.body.push_str("data: [DONE]\n\n");
    reply
}

fn messages_reply() -> Reply {
    Reply::sse(&[
        json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant",
               "content": [], "model": "m", "stop_reason": null, "usage": {"input_tokens": 10, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": 2}}),
        json!({"type": "message_stop"}),
    ])
}

fn responses_reply() -> Reply {
    Reply::sse(&[
        json!({"type": "response.created", "response": {"id": "resp_1"}}),
        json!({"type": "response.output_item.added", "output_index": 0,
               "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": []}}),
        json!({"type": "response.output_text.delta", "output_index": 0, "delta": "ok"}),
        json!({"type": "response.output_item.done", "output_index": 0,
               "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]}}),
        json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed",
               "usage": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12}}}),
    ])
}

fn answer(request: &Request) -> Reply {
    if request.path.ends_with("/chat/completions") {
        chat_reply()
    } else if request.path.ends_with("/messages") {
        messages_reply()
    } else if request.path.ends_with("/responses") {
        responses_reply()
    } else {
        Reply::status(404)
    }
}

struct Setup {
    _home: tempfile::TempDir,
    server: FakeServer,
    credentials: Arc<CredentialFile>,
    catalog: Arc<Catalog>,
    factory: ProviderFactory,
    settings: Settings,
}

const KEYS: [(ApiKeyKind, &str); 6] = [
    (ApiKeyKind::OpenAi, "fake-openai-key"),
    (ApiKeyKind::Anthropic, "sk-ant-api03-fake-anthropic"),
    (ApiKeyKind::DeepSeek, "fake-deepseek-key"),
    (ApiKeyKind::OpencodeGo, "fake-opencode-key"),
    (ApiKeyKind::CommandCode, "fake-command-key"),
    (ApiKeyKind::LocalLlm, "fake-local-key"),
];

fn save_key(credentials: &CredentialFile, local_url: &str, kind: ApiKeyKind, key: &str) {
    if kind == ApiKeyKind::LocalLlm {
        credentials.set_local_llm_key(local_url, key).unwrap();
    } else {
        credentials.set_api_key(kind, key).unwrap();
    }
}

async fn setup_with(
    handler: impl Fn(&Request) -> Reply + Send + Sync + 'static,
    keys: &[(ApiKeyKind, &str)],
) -> Setup {
    let server = FakeServer::start(handler).await;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("command-code-models.json"),
        json!({"models": [
            {"id": "deepseek/deepseek-v4-pro", "name": "DS", "contextWindow": 200000, "endpoint": "chat"},
            {"id": "claude-sonnet-5-5", "name": "Sonnet", "contextWindow": 200000, "endpoint": "messages"},
        ], "checkedAt": 1})
        .to_string(),
    )
    .unwrap();
    let credentials = Arc::new(CredentialFile::new(home.path()));
    let local_url = format!("{}/local/v1", server.url);
    for (kind, key) in keys {
        save_key(&credentials, &local_url, *kind, key);
    }
    let catalog = Arc::new(Catalog::new(home.path()));
    let factory = ProviderFactory::with_endpoints(
        credentials.clone(),
        catalog.clone(),
        ProviderEndpoints::loopback(&server.url).unwrap(),
    )
    .unwrap();
    let settings = Settings {
        anthropic_workspace_id: Some("wrkspc_fake1".into()),
        local_llm: LocalLlmSettings {
            base_url: Some(local_url),
            models: vec![LocalModel {
                id: "qwen3:8b".into(),
                context_window: Some(16_000),
                max_tokens: None,
                timings_per_token: false,
            }],
            ..LocalLlmSettings::default()
        },
        ..Settings::default()
    };
    Setup {
        _home: home,
        server,
        credentials,
        catalog,
        factory,
        settings,
    }
}

async fn setup() -> Setup {
    setup_with(answer, &KEYS).await
}

impl Setup {
    fn model(&self, provider: &str, id: &str, effort: Option<&str>) -> ModelRef {
        let accounts = Accounts::read(&self.credentials).unwrap();
        self.catalog
            .snapshot(&self.settings, &accounts)
            .find(provider, id)
            .unwrap_or_else(|| panic!("{provider}/{id} is in the catalog"))
            .model_ref(effort, &self.settings)
    }

    /// One turn; returns the final message and the requests it made.
    async fn run(&self, model: &ModelRef, context: &Context) -> (AssistantMessage, Vec<Request>) {
        let provider = self.factory.build(model, &self.settings).unwrap();
        assert_eq!(provider.id(), model.provider);
        let options = StreamOptions {
            session_id: Some("session-1".into()),
            ..StreamOptions::default()
        };
        let mut events = provider
            .stream(model, context, &options, CancellationToken::new())
            .await
            .unwrap();
        let mut last = None;
        while let Some(event) = events.next().await {
            match event {
                StreamEvent::Done { message } | StreamEvent::Error { message } => {
                    last = Some(message)
                }
                _ => {}
            }
        }
        (last.expect("a final message"), self.server.take())
    }

    async fn turn(
        &self,
        provider: &str,
        id: &str,
        effort: Option<&str>,
    ) -> (AssistantMessage, Request) {
        let model = self.model(provider, id, effort);
        let (message, mut requests) = self.run(&model, &hello()).await;
        assert_eq!(message.stop_reason, StopReason::Stop, "{:?}", message.error);
        assert_eq!(message.provider, model.provider);
        assert_eq!(requests.len(), 1, "{requests:?}");
        let request = requests.remove(0);
        assert_eq!(request.json()["model"], id);
        (message, request)
    }
}

fn hello() -> Context {
    Context {
        system_prompt: "be brief".into(),
        messages: vec![Message::User(UserMessage {
            content: vec![ContentBlock::text("hello")],
            timestamp: ad_core::now_ms(),
        })],
        tools: Vec::new(),
    }
}

fn bearer(key: &str) -> String {
    format!("Bearer {key}")
}

/// No request may carry any key but `own`.
fn only_key(request: &Request, own: &str) {
    let text = format!("{request:?}");
    for (_, key) in KEYS {
        if key != own {
            assert!(
                !text.contains(key),
                "{} carries another route's key",
                request.path
            );
        }
    }
}

#[tokio::test]
async fn api_key_routes_use_their_own_server_and_key() {
    let setup = setup().await;
    let (_, request) = setup.turn("openai", "gpt-6-luna", Some("low")).await;
    assert_eq!(request.path, "/openai/v1/responses");
    assert_eq!(
        request.header("authorization"),
        Some(bearer("fake-openai-key").as_str())
    );
    assert_eq!(request.json()["reasoning"]["effort"], "low");
    only_key(&request, "fake-openai-key");

    let (_, request) = setup
        .turn("anthropic", "claude-haiku-5-5", Some("low"))
        .await;
    assert_eq!(request.path, "/anthropic/v1/messages");
    assert_eq!(
        request.header("x-api-key"),
        Some("sk-ant-api03-fake-anthropic")
    );
    assert_eq!(
        request.header("anthropic-workspace-id"),
        Some("wrkspc_fake1")
    );
    only_key(&request, "sk-ant-api03-fake-anthropic");

    let (_, request) = setup
        .turn("deepseek", "deepseek-v4-pro", Some("high"))
        .await;
    assert_eq!(request.path, "/deepseek/chat/completions");
    assert_eq!(
        request.header("authorization"),
        Some(bearer("fake-deepseek-key").as_str())
    );
    assert_eq!(request.json()["thinking"]["type"], "enabled");
    assert_eq!(request.json()["reasoning_effort"], "high");
    only_key(&request, "fake-deepseek-key");
}

#[tokio::test]
async fn opencode_go_routes_each_model_by_its_protocol() {
    let mut setup = setup().await;
    setup.settings.context_limits.models.insert(
        ad_config::model_value::model_value("opencode-go", "deepseek-v4-pro"),
        Some(272_000),
    );
    let (_, request) = setup
        .turn("opencode-go", "deepseek-v4-pro", Some("max"))
        .await;
    assert_eq!(request.path, "/opencode/openai/v1/chat/completions");
    assert_eq!(request.json()["max_tokens"], 54_400);
    assert_eq!(request.header("x-opencode-session"), Some("session-1"));
    assert_eq!(
        request.header("authorization"),
        Some(bearer("fake-opencode-key").as_str())
    );
    only_key(&request, "fake-opencode-key");

    let (_, request) = setup
        .turn("opencode-go", "claude-haiku-5-5", Some("low"))
        .await;
    assert_eq!(request.path, "/opencode/anthropic/v1/messages");
    assert_eq!(request.header("x-opencode-session"), Some("session-1"));
    assert_eq!(request.header("x-api-key"), Some("fake-opencode-key"));
    assert_eq!(request.header("anthropic-workspace-id"), None);
    // The OpenAI route itself keeps OpenAI's session header.
    let (_, openai) = setup.turn("openai", "gpt-6-luna", Some("low")).await;
    assert_eq!(openai.header("session_id"), Some("session-1"));
    assert_eq!(openai.header("x-opencode-session"), None);
    only_key(&request, "fake-opencode-key");

    let (message, request) = setup.turn("opencode-go", "gpt-6-luna", Some("low")).await;
    assert_eq!(request.path, "/opencode/openai/v1/responses");
    assert_eq!(request.header("x-opencode-session"), Some("session-1"));
    assert_eq!(request.header("x-client-request-id"), Some("session-1"));
    assert_eq!(request.header("session_id"), None);
    assert_eq!(
        request.header("authorization"),
        Some(bearer("fake-opencode-key").as_str())
    );
    only_key(&request, "fake-opencode-key");
    // A follow-up with that reply is still this provider's history.
    let model = setup.model("opencode-go", "gpt-6-luna", Some("low"));
    let mut context = hello();
    context.messages.push(Message::Assistant(message));
    context.messages.extend(hello().messages);
    let (reply, _) = setup.run(&model, &context).await;
    assert_eq!(
        (reply.provider.as_str(), reply.stop_reason),
        ("opencode-go", StopReason::Stop)
    );
}

#[tokio::test]
async fn command_code_and_local_routes() {
    let mut setup = setup().await;
    setup.settings.command_code_zdr = true;
    let (_, request) = setup
        .turn("command-code", "deepseek/deepseek-v4-pro", Some("high"))
        .await;
    assert_eq!(request.path, "/command-code/provider/v1/chat/completions");
    assert_eq!(request.header("x-cmd-zdr"), Some("1"));
    assert_eq!(
        request.header("authorization"),
        Some(bearer("fake-command-key").as_str())
    );
    only_key(&request, "fake-command-key");

    let (_, request) = setup
        .turn("command-code-claude", "claude-sonnet-5-5", Some("high"))
        .await;
    assert_eq!(request.path, "/command-code/provider/v1/messages");
    assert_eq!(request.header("x-cmd-zdr"), Some("1"));
    assert_eq!(request.header("x-api-key"), Some("fake-command-key"));
    assert_eq!(request.json()["thinking"]["type"], "adaptive");
    only_key(&request, "fake-command-key");

    setup.settings.command_code_zdr = false;
    let (_, request) = setup
        .turn("command-code", "deepseek/deepseek-v4-pro", None)
        .await;
    assert_eq!(request.header("x-cmd-zdr"), None);

    let (_, request) = setup.turn("local-llm", "qwen3:8b", Some("high")).await;
    assert_eq!(request.path, "/local/v1/chat/completions");
    assert_eq!(
        request.header("authorization"),
        Some(bearer("fake-local-key").as_str())
    );
    assert!(request.json().get("reasoning_effort").is_none());
    only_key(&request, "fake-local-key");

    // Without a key, the local server gets none.
    setup
        .credentials
        .remove_api_key(ApiKeyKind::LocalLlm)
        .unwrap();
    let (_, request) = setup.turn("local-llm", "qwen3:8b", None).await;
    assert_eq!(request.header("authorization"), None);
}

#[tokio::test]
async fn the_local_key_does_not_follow_a_changed_server_address() {
    let mut setup = setup().await;
    let elsewhere = FakeServer::start(answer).await;
    // The address can change without the connect screen (a settings update, an
    // import, an edit by hand).
    setup.settings.local_llm.base_url = Some(format!("{}/local/v1", elsewhere.url));
    let model = setup.model("local-llm", "qwen3:8b", None);
    let (message, _) = setup.run(&model, &hello()).await;
    assert_eq!(message.stop_reason, StopReason::Stop, "{:?}", message.error);
    let requests = elsewhere.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("authorization"), None);
    let view = ad_config::accounts_view(&setup.credentials, &setup.settings, &setup.catalog);
    assert_eq!(
        view["localLlm"],
        json!({"configured": true, "keyed": false, "masked": null})
    );
}

#[tokio::test]
async fn the_chatgpt_route_uses_the_saved_sign_in() {
    let setup = setup().await;
    setup
        .credentials
        .save(&ChatGptCredential {
            issuer: format!("{}/issuer", setup.server.url),
            subject: "subject".into(),
            client_id: "client".into(),
            access_token: Some("fake-chatgpt-access".into()),
            refresh_token: Some("fake-chatgpt-refresh".into()),
            expires_at: Some("2099-01-01T00:00:00Z".into()),
            scopes: vec![SIWC_PLAN_SCOPE.into()],
            ..ChatGptCredential::default()
        })
        .await
        .unwrap();
    let mut model = setup.model("openai-codex", "gpt-6-luna", Some("low"));
    // A level the model lacks becomes the highest one below it.
    model.reasoning = Some("minimal".into());
    let (message, requests) = setup.run(&model, &hello()).await;
    assert_eq!(message.stop_reason, StopReason::Stop, "{:?}", message.error);
    assert_eq!(message.provider, "openai-codex");
    let request = &requests[0];
    assert_eq!(request.path, "/chatgpt/responses");
    assert_eq!(
        request.header("authorization"),
        Some(bearer("fake-chatgpt-access").as_str())
    );
    assert_eq!(request.json()["reasoning"]["effort"], "low");
    only_key(request, "none");
}

#[tokio::test]
async fn the_old_deepseek_id_means_deepseek() {
    let setup = setup().await;
    let mut model = setup.model("deepseek-official", "deepseek-v4-pro", Some("high"));
    assert_eq!(model.provider, "deepseek");
    model.provider = "deepseek-official".into();
    let provider = setup.factory.build(&model, &setup.settings).unwrap();
    let mut context = hello();
    context.messages.push(Message::Assistant(AssistantMessage {
        content: vec![ContentBlock::text("before")],
        provider: "deepseek-official".into(),
        model: "deepseek-v4-pro".into(),
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        error: None,
        provider_state: None,
        timestamp: ad_core::now_ms(),
    }));
    context.messages.extend(hello().messages);
    let mut events = provider
        .stream(
            &model,
            &context,
            &StreamOptions::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut done = None;
    while let Some(event) = events.next().await {
        if let StreamEvent::Done { message } = event {
            done = Some(message);
        }
    }
    assert_eq!(done.unwrap().provider, "deepseek");
    assert_eq!(setup.server.take()[0].path, "/deepseek/chat/completions");
}

fn build_error(setup: &Setup, provider: &str, id: &str) -> BuildError {
    let model = ModelRef {
        provider: provider.into(),
        id: id.into(),
        reasoning: None,
        context_window: 100_000,
        max_output: 1000,
        supports_images: false,
    };
    match setup.factory.build(&model, &setup.settings) {
        Ok(_) => panic!("{provider}/{id} was built"),
        Err(error) => error,
    }
}

#[tokio::test]
async fn nothing_is_substituted_when_a_route_cannot_run() {
    let mut setup = setup_with(answer, &[]).await;
    for (provider, kind) in [
        ("openai", ApiKeyKind::OpenAi),
        ("anthropic", ApiKeyKind::Anthropic),
        ("deepseek", ApiKeyKind::DeepSeek),
        ("deepseek-official", ApiKeyKind::DeepSeek),
        ("opencode-go", ApiKeyKind::OpencodeGo),
        ("command-code", ApiKeyKind::CommandCode),
        ("command-code-claude", ApiKeyKind::CommandCode),
    ] {
        match build_error(&setup, provider, "claude-sonnet-5-5") {
            BuildError::MissingKey(missing) => assert_eq!(missing, kind, "{provider}"),
            other => panic!("{provider}: {other}"),
        }
    }
    let local_url = setup.settings.local_llm.base_url.clone().unwrap();
    for (kind, key) in KEYS {
        save_key(&setup.credentials, &local_url, kind, key);
    }
    for (provider, id) in [
        ("opencode-go", "no-such-model"),
        ("opencode-go", "gemini-4-argon"),
        ("command-code", "claude-sonnet-5-5"),
        ("command-code-claude", "deepseek/deepseek-v4-pro"),
        ("local-llm", "not-listed"),
    ] {
        let error = build_error(&setup, provider, id);
        assert!(
            matches!(error, BuildError::UnknownModel { .. }),
            "{provider}/{id}: {error}"
        );
    }
    for provider in ["claude", "codex", "openscale", ""] {
        let error = build_error(&setup, provider, "x");
        assert!(matches!(error, BuildError::UnknownProvider(_)), "{error}");
    }
    setup.settings.local_llm = LocalLlmSettings::default();
    assert!(matches!(
        build_error(&setup, "local-llm", "qwen3:8b"),
        BuildError::NoLocalServer
    ));
    assert!(setup.server.requests().is_empty(), "building sends nothing");

    // A provider refuses a model of another route.
    let anthropic = setup.model("anthropic", "claude-haiku-5-5", None);
    let provider = setup.factory.build(&anthropic, &setup.settings).unwrap();
    let mut other = anthropic.clone();
    other.provider = "command-code-claude".into();
    let result = provider
        .stream(
            &other,
            &hello(),
            &StreamOptions::default(),
            CancellationToken::new(),
        )
        .await;
    assert!(result.is_err());
    assert!(setup.server.requests().is_empty());
}

#[tokio::test]
async fn providers_retry_at_most_twice_before_any_reply() {
    let setup = setup_with(
        |_| {
            let mut reply = Reply::status(429);
            reply.headers.push(("retry-after", "0".into()));
            reply
        },
        &KEYS,
    )
    .await;
    for (provider, id) in [
        ("openai", "gpt-6-luna"),
        ("anthropic", "claude-haiku-5-5"),
        ("deepseek", "deepseek-flash"),
        ("opencode-go", "gpt-6-luna"),
        ("opencode-go", "claude-haiku-5-5"),
        ("local-llm", "qwen3:8b"),
    ] {
        let model = setup.model(provider, id, None);
        let (message, requests) = setup.run(&model, &hello()).await;
        assert_eq!(message.stop_reason, StopReason::Error);
        assert_eq!(requests.len(), 3, "{provider}/{id}");
        let error = message.error.unwrap_or_default();
        for (_, key) in KEYS {
            assert!(!error.contains(key), "{error}");
        }
    }
}

#[tokio::test]
async fn without_retry_after_every_route_leaves_retrying_to_the_agent() {
    let setup = setup_with(|_| Reply::status(503), &KEYS).await;
    for (provider, id) in [
        ("openai", "gpt-6-luna"),
        ("anthropic", "claude-haiku-5-5"),
        ("deepseek", "deepseek-flash"),
        ("opencode-go", "deepseek-v4-pro"),
        ("opencode-go", "gpt-6-luna"),
        ("opencode-go", "claude-haiku-5-5"),
        ("command-code", "deepseek/deepseek-v4-pro"),
        ("command-code-claude", "claude-sonnet-5-5"),
        ("local-llm", "qwen3:8b"),
    ] {
        let model = setup.model(provider, id, None);
        let (message, requests) = setup.run(&model, &hello()).await;
        assert_eq!(message.stop_reason, StopReason::Error);
        assert_eq!(requests.len(), 1, "{provider}/{id}");
    }
}

#[tokio::test]
async fn the_accounts_view_shows_masked_keys_only() {
    let setup = setup().await;
    let view = ad_config::accounts_view(&setup.credentials, &setup.settings, &setup.catalog);
    assert_eq!(
        view["claude"],
        json!({"configured": true, "masked": "sk-ant-…opic", "workspaceId": "wrkspc_fake1"})
    );
    assert_eq!(view["deepseek"]["masked"], "fake-de…-key");
    assert_eq!(view["commandCode"]["modelsCheckedAt"], 1);
    assert_eq!(
        view["localLlm"],
        json!({"configured": true, "keyed": true, "masked": "fake-lo…-key"})
    );
    assert_eq!(view["chatgpt"]["signedIn"], false);
    assert_eq!(view["error"], Value::Null);
    for (_, key) in KEYS {
        assert!(!view.to_string().contains(key));
    }
    std::fs::write(setup.credentials.path(), "{broken").unwrap();
    let view = ad_config::accounts_view(&setup.credentials, &setup.settings, &setup.catalog);
    assert!(
        view["error"].as_str().unwrap().contains("壊れています"),
        "{view}"
    );
    assert_eq!(view["claude"]["configured"], false);
    assert_eq!(
        std::fs::read_to_string(setup.credentials.path()).unwrap(),
        "{broken"
    );
    assert!(setup.server.requests().is_empty());
}

#[tokio::test]
async fn a_changed_key_applies_to_the_next_request() {
    let setup = setup().await;
    let model = setup.model("anthropic", "claude-haiku-5-5", None);
    let provider = setup.factory.build(&model, &setup.settings).unwrap();
    let mut used: Vec<Value> = Vec::new();
    for key in ["sk-ant-api03-fake-anthropic", "sk-ant-api03-fake-second"] {
        setup
            .credentials
            .set_api_key(ApiKeyKind::Anthropic, key)
            .unwrap();
        let mut events = provider
            .stream(
                &model,
                &hello(),
                &StreamOptions::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        while events.next().await.is_some() {}
        let request = setup.server.take().remove(0);
        assert_eq!(request.header("x-api-key"), Some(key));
        used.push(request.json()["model"].clone());
    }
    assert_eq!(used.len(), 2);
    setup
        .credentials
        .remove_api_key(ApiKeyKind::Anthropic)
        .unwrap();
    let result = provider
        .stream(
            &model,
            &hello(),
            &StreamOptions::default(),
            CancellationToken::new(),
        )
        .await;
    assert!(result.is_err());
    assert!(setup.server.requests().is_empty());
}

#[tokio::test]
async fn local_llm_thinking_dialect_is_sent_on_wire() {
    use ad_config::settings::LocalLlmThinking;
    let mut setup = setup().await;
    setup.settings.local_llm.thinking = LocalLlmThinking::Qwen;
    let model = setup.model("local-llm", "qwen3:8b", Some("high"));
    let provider = setup.factory.build(&model, &setup.settings).unwrap();
    let mut events = provider
        .stream(
            &model,
            &hello(),
            &StreamOptions::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while events.next().await.is_some() {}
    let body = setup.server.take().remove(0).json();
    assert_eq!(body["enable_thinking"], json!(true));
    assert!(body.get("reasoning_effort").is_none());

    setup.settings.local_llm.thinking = LocalLlmThinking::ReasoningEffort;
    let model = setup.model("local-llm", "qwen3:8b", Some("off"));
    let provider = setup.factory.build(&model, &setup.settings).unwrap();
    let mut events = provider
        .stream(
            &model,
            &hello(),
            &StreamOptions::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while events.next().await.is_some() {}
    let body = setup.server.take().remove(0).json();
    assert_eq!(body["reasoning_effort"], json!("none"));
}
