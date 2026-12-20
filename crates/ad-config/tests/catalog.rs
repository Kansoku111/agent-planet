mod support;

use std::collections::BTreeSet;

use ad_config::catalog::{Accounts, Api, Billing, Catalog, Endpoints};
use ad_config::credentials::ApiKeyKind;
use ad_config::model_value::model_value;
use ad_config::settings::{LocalLlmSettings, Settings};
use ad_core::Usage;
use ad_provider_chat::local::LocalModel;
use serde_json::{Value, json};
use support::{FakeServer, Reply};

fn accounts(keys: &[ApiKeyKind]) -> Accounts {
    Accounts {
        keys: keys.iter().copied().collect(),
        chatgpt_identity: None,
    }
}

fn providers(catalog: &Catalog, settings: &Settings, accounts: &Accounts) -> BTreeSet<String> {
    catalog
        .snapshot(settings, accounts)
        .models
        .iter()
        .map(|m| m.provider.clone())
        .collect()
}

#[test]
fn without_keys_only_the_subscription_and_claude_are_offered() {
    let home = tempfile::tempdir().unwrap();
    let catalog = Catalog::new(home.path());
    let settings = Settings::default();
    assert_eq!(
        providers(&catalog, &settings, &Accounts::default()),
        BTreeSet::from(["anthropic".to_owned(), "openai-codex".to_owned()])
    );
    let snapshot = catalog.snapshot(&settings, &Accounts::default());
    let luna = snapshot.find("openai-codex", "gpt-6-luna").unwrap();
    assert_eq!(luna.context_window, 272_000);
    assert_eq!(luna.max_output, 32_768);
    assert!(luna.supports_images);
    assert_eq!(luna.billing(), Billing::Subscription);
    assert!(luna.reasoning_efforts.contains(&"low".to_owned()));
    assert!(!luna.reasoning_efforts.contains(&"minimal".to_owned()));
    let ui = snapshot.to_json();
    let ids: Vec<&str> = ui["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"claude-haiku-5-5"));
    assert!(
        !ids.contains(&"claude-haiku-4-5-20251001"),
        "dated ids are not listed"
    );
    assert!(
        snapshot
            .find("anthropic", "claude-haiku-4-5-20251001")
            .is_some()
    );
    assert_eq!(ui["providers"]["openai-codex"], "ChatGPT");
    assert_eq!(
        ui["effortsByModel"][model_value("openai-codex", "gpt-6-luna")][0],
        json!({"value": "low", "name": "Low"})
    );
    assert_eq!(ui["fallbackEfforts"].as_array().unwrap().len(), 3);
    assert!(
        ui["models"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["value"].is_string())
    );
}

#[test]
fn keys_and_a_local_server_add_their_models() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("command-code-models.json"),
        json!({"models": [
            {"id": "deepseek/deepseek-v4.1-flash", "name": "DS", "contextWindow": 1000000, "endpoint": "chat"},
            {"id": "claude-sonnet-4-6", "name": "Sonnet", "contextWindow": 200000, "endpoint": "messages"},
            {"id": "unknown/model", "name": "U", "contextWindow": 32000, "endpoint": "chat"},
        ], "skipped": 2, "checkedAt": 1})
        .to_string(),
    )
    .unwrap();
    let catalog = Catalog::new(home.path());
    let settings = Settings {
        local_llm: LocalLlmSettings {
            base_url: Some("http://127.0.0.1:47831/v1".into()),
            models: vec![LocalModel {
                id: "gyro-gyro-s-abliterated-huihui".into(),
                context_window: Some(8192),
                max_tokens: None,
                timings_per_token: false,
            }],
            ..LocalLlmSettings::default()
        },
        ..Settings::default()
    };
    let all = accounts(&ApiKeyKind::ALL);
    let snapshot = catalog.snapshot(&settings, &all);
    for provider in [
        "openai",
        "deepseek",
        "opencode-go",
        "command-code",
        "command-code-claude",
        "local-llm",
    ] {
        assert!(
            snapshot.models.iter().any(|m| m.provider == provider),
            "{provider}"
        );
    }
    let deepseek = snapshot
        .find("deepseek-official", "deepseek-v4-pro")
        .unwrap();
    assert_eq!(deepseek.provider, "deepseek");
    assert_eq!(deepseek.api, Api::Chat);
    assert_eq!(deepseek.billing(), Billing::PerToken);
    assert_eq!(deepseek.reasoning_efforts, ["off", "low", "high", "max"]);
    let usage = Usage {
        input: 1_000_000,
        ..Usage::default()
    };
    assert_eq!(deepseek.cost_usd(&usage, None), Some(1.32));

    let ds = snapshot
        .find("command-code", "deepseek/deepseek-v4.1-flash")
        .unwrap();
    assert!(ds.supports_images);
    assert_eq!(ds.reasoning_efforts, ["low", "high", "max"]);
    let sonnet = snapshot
        .find("command-code-claude", "claude-sonnet-4-6")
        .unwrap();
    assert!(!sonnet.reasoning_efforts.contains(&"xhigh".to_owned()));
    assert!(sonnet.pricing.is_some());
    let unknown = snapshot.find("command-code", "unknown/model").unwrap();
    assert_eq!(
        unknown.max_output, 8000,
        "never more than a quarter of a small window"
    );
    assert!(unknown.reasoning_efforts.is_empty() && unknown.pricing.is_none());
    assert_eq!(catalog.command_code_status().skipped, 2);

    let local = snapshot
        .find("local-llm", "gyro-gyro-s-abliterated-huihui")
        .unwrap();
    assert_eq!(local.reasoning_efforts, ["off", "low", "medium", "high"]);
    assert!(local.supports_images);
    assert_eq!(local.context_window, 8192);

    // Every OpenCode Go model speaks one of the three supported protocols.
    let opencode: Vec<_> = snapshot
        .models
        .iter()
        .filter(|m| m.provider == "opencode-go")
        .collect();
    assert!(opencode.iter().any(|m| m.api == Api::Chat));
    assert!(opencode.iter().any(|m| m.api == Api::Messages));
    assert!(opencode.iter().any(|m| m.api == Api::Responses));
    assert!(opencode.iter().all(|m| m.id != "gemini-4-argon"));
    // The OpenAI API picker shows current models only; older ones stay usable.
    assert!(snapshot.find("openai", "gpt-6-luna").unwrap().listed);
    assert!(!snapshot.find("openai", "gpt-4o").unwrap().listed);
}

#[test]
fn context_limits_are_saved_per_provider_and_model() {
    use ad_config::settings::SettingsStore;
    let home = tempfile::tempdir().unwrap();
    let catalog = Catalog::new(home.path());
    let store = || {
        SettingsStore::open(home.path(), Settings::default())
            .unwrap()
            .0
    };
    let settings = store();
    let go = model_value("opencode-go", "deepseek-v4-pro");
    let flash = model_value("opencode-go", "deepseek-v4.1-flash");
    let luna = model_value("openai-codex", "gpt-6-luna");
    settings
        .update(&json!({"contextLimits": {"openai-codex": 64000}}))
        .unwrap();
    settings
        .update(&json!({"contextLimits": {"models": {&go: 272000, &luna: null}}}))
        .unwrap();
    settings
        .update(&json!({"contextLimits": {"models": {&flash: 128000}}}))
        .unwrap();
    let reloaded = store().get();
    let snapshot = catalog.snapshot(
        &reloaded,
        &accounts(&[ApiKeyKind::DeepSeek, ApiKeyKind::OpencodeGo]),
    );
    let selected = |key: &str| snapshot.find_value(key).unwrap().model_ref(None, &reloaded);
    let pro = selected(&go);
    assert_eq!((pro.context_window, pro.max_output), (272_000, 54_400));
    assert_eq!(selected(&flash).context_window, 128_000);
    assert_eq!(
        selected(&model_value("deepseek", "deepseek-v4-pro")).context_window,
        1_048_576
    );
    assert_eq!(selected(&luna).context_window, 272_000);
    let other = snapshot
        .models
        .iter()
        .find(|m| m.provider == "openai-codex" && m.value() != luna)
        .unwrap();
    assert_eq!(selected(&other.value()).context_window, 64_000);
    let ui = snapshot.to_json();
    let entry = ui["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["value"] == go)
        .unwrap();
    assert_eq!(entry["contextWindow"], 1_000_000);
    assert_eq!(entry["maxContextWindow"], 1_000_000);
    settings
        .update(&json!({"contextLimits": {"models": {&go: null}}}))
        .unwrap();
    let reset = snapshot
        .find_value(&go)
        .unwrap()
        .model_ref(None, &store().get());
    assert_eq!(
        (reset.context_window, reset.max_output),
        (1_000_000, 384_000)
    );
}

#[test]
fn a_chosen_context_size_and_effort_shape_the_model_ref() {
    let home = tempfile::tempdir().unwrap();
    let catalog = Catalog::new(home.path());
    let mut settings = Settings::default();
    let snapshot = catalog.snapshot(&settings, &Accounts::default());
    let luna = snapshot
        .find_value(&model_value("openai-codex", "gpt-6-luna"))
        .unwrap();
    let plain = luna.model_ref(None, &settings);
    assert_eq!((plain.context_window, plain.max_output), (272_000, 32_768));
    assert_eq!(plain.reasoning, None);
    assert_eq!(
        luna.model_ref(Some("minimal"), &settings)
            .reasoning
            .as_deref(),
        Some("low")
    );
    settings.context_limits.openai_codex = Some(64_000);
    let narrow = luna.model_ref(Some("high"), &settings);
    assert_eq!((narrow.context_window, narrow.max_output), (64_000, 12_800));
    settings.context_limits.openai_codex = Some(1_000_000);
    let wide = luna.model_ref(None, &settings);
    assert_eq!(
        wide.context_window,
        luna.max_context_window.max(luna.context_window)
    );
    assert_eq!(wide.max_output, 32_768);
    // Other providers keep their own sizes.
    let claude = snapshot.find("anthropic", "claude-haiku-5-5").unwrap();
    assert_eq!(
        claude.model_ref(None, &settings).context_window,
        claude.context_window
    );
}

#[test]
fn persistent_is_opt_in_for_the_astra_63_responses_route() {
    let home = tempfile::tempdir().unwrap();
    let settings = Settings::default();
    let snapshot = Catalog::new(home.path()).snapshot(&settings, &accounts(&[ApiKeyKind::OpenAi]));
    let astra = snapshot.find("openai", "gpt-6.3-astra").unwrap();
    let catalog = snapshot.to_json();
    assert_eq!(
        catalog["effortsByModel"][astra.value()]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["value"],
        "persistent"
    );
    for level in ["medium", "max", "persistent"] {
        let selected = astra.model_ref(Some(level), &settings);
        assert_eq!(selected.reasoning.as_deref(), Some(level));
    }
    for model in &snapshot.models {
        if model.value() != astra.value() {
            let selected = model.model_ref(Some("persistent"), &settings);
            assert_ne!(selected.reasoning.as_deref(), Some("persistent"));
        }
    }
}

#[test]
fn published_gpt_rates_apply_on_each_official_route() {
    let home = tempfile::tempdir().unwrap();
    let ids = ["gpt-6.2-sol", "gpt-6.2-astra", "gpt-6.3-astra", "gpt-new"];
    let models: Vec<_> = ids
        .iter()
        .map(|id| json!({
            "id": id, "name": id, "context_window": 500000, "max_context_window": 1050000,
            "max_output": 32768, "supports_images": true, "reasoning_efforts": ["low"], "listed": true,
        }))
        .collect();
    std::fs::write(
        home.path().join("siwc-models.json"),
        json!({"identity": "client:me", "fetchedAt": 5, "models": models}).to_string(),
    )
    .unwrap();
    let catalog = Catalog::new(home.path());
    let snapshot = catalog.snapshot(
        &Settings::default(),
        &Accounts {
            chatgpt_identity: Some("client:me".into()),
            ..Accounts::default()
        },
    );
    let mut usage = Usage {
        input: 200_000,
        cache_read: 70_000,
        cache_write: 2_000,
        output: 10_000,
        reasoning: 5_000,
    };
    let cost = |id: &str, usage: &Usage| {
        let model = snapshot.find("openai-codex", id).unwrap();
        assert_eq!(model.billing(), Billing::Subscription);
        model.cost_usd(usage, None)
    };
    for (id, short, long) in [
        (ids[0], 0.512, 0.974004),
        (ids[1], 2.048, 3.896016),
        (ids[2], 2.048, 3.896016),
    ] {
        usage.input = 200_000;
        assert!((cost(id, &usage).unwrap() - short).abs() < 1e-9);
        usage.input += 1;
        assert!((cost(id, &usage).unwrap() - long).abs() < 1e-9);
    }
    assert_eq!(cost(ids[3], &usage), None);
    assert!(
        snapshot.find("openai", ids[0]).is_none(),
        "an API key is required"
    );

    let models: Vec<_> = ids[..3]
        .iter()
        .map(|id| {
            json!({
                "id": id, "name": id, "contextWindow": 1050000, "endpoint": "chat",
            })
        })
        .collect();
    std::fs::write(
        home.path().join("command-code-models.json"),
        json!({"checkedAt": 5, "models": models}).to_string(),
    )
    .unwrap();
    let snapshot = Catalog::new(home.path()).snapshot(
        &Settings::default(),
        &accounts(&[ApiKeyKind::OpenAi, ApiKeyKind::CommandCode]),
    );
    for (id, expected) in [(ids[0], 0.974004), (ids[1], 3.896016), (ids[2], 3.896016)] {
        for (provider, billing, api) in [
            ("openai", Billing::PerToken, Api::Responses),
            ("command-code", Billing::Subscription, Api::Chat),
        ] {
            let model = snapshot.find(provider, id).expect("the model is offered");
            assert!(model.listed);
            assert_eq!(model.billing(), billing);
            assert_eq!(model.api, api);
            assert!((model.cost_usd(&usage, None).unwrap() - expected).abs() < 1e-9);
        }
    }
}

/// One OpenAI model as OpenCode's registry gives it.
fn registry_model(id: &str, cost: Value) -> Value {
    json!({"id": id, "name": id, "cost": cost})
}

fn openai_registry() -> Value {
    let rates = json!({"input": 3, "output": 15, "cache_read": 0.3, "cache_write": 3.75});
    let mut next = rates.clone();
    next["input_audio"] = json!(3);
    next["tiers"] = json!([{"input": 6, "output": 22.5, "cache_read": 0.6, "cache_write": 7.5,
        "tier": {"type": "context", "size": 272000}}]);
    next["context_over_200k"] =
        json!({"input": 6, "output": 22.5, "cache_read": 0.6, "cache_write": 7.5});
    let mut odd = rates.clone();
    odd["reasoning"] = json!(0);
    let mut bad_tier = rates.clone();
    bad_tier["tiers"] = json!([{"input": 6, "output": 22.5, "tier": {"type": "time", "size": 1}}]);
    let mut no_tiers = rates.clone();
    no_tiers["context_over_200k"] = json!({"input": 6, "output": 22.5});
    json!({
        "openai": {"id": "openai", "models": {
            // A bundled price is never replaced.
            "gpt-6.2-astra": registry_model("gpt-6.2-astra", json!({"input": 0, "output": 0})),
            "gpt-next": registry_model("gpt-next", next),
            "gpt-no-cache-write": registry_model("gpt-no-cache-write", json!({"input": 3, "output": 15, "cache_read": 0.3})),
            "gpt-odd": registry_model("gpt-odd", odd),
            "gpt-bad-tier": registry_model("gpt-bad-tier", bad_tier),
            "gpt-no-tiers": registry_model("gpt-no-tiers", no_tiers),
            "gpt-negative": registry_model("gpt-negative", json!({"input": -1, "output": 15})),
            "gpt-mismatch": registry_model("gpt-other", rates.clone()),
        }},
        // A reseller's rates are not OpenAI's.
        "openrouter": {"id": "openrouter", "models": {
            "gpt-reseller": registry_model("gpt-reseller", rates),
        }},
    })
}

#[tokio::test]
async fn the_registry_fills_only_missing_openai_prices() {
    let server = FakeServer::start(|request| match request.path.as_str() {
        "/registry" => Reply::json(openai_registry()),
        "/command-code/models" => Reply::json(json!({"data": [
            {"id": "gpt-next", "name": "Next", "context_length": 1050000, "supported_endpoints": ["/chat/completions"]},
            {"id": "gpt-next-claude", "name": "Next", "context_length": 1050000, "supported_endpoints": ["/messages"]},
        ]})),
        _ => Reply::status(404),
    })
    .await;
    let ids = [
        "gpt-6.2-astra",
        "gpt-next",
        "gpt-no-cache-write",
        "gpt-odd",
        "gpt-bad-tier",
        "gpt-no-tiers",
        "gpt-negative",
        "gpt-mismatch",
        "gpt-reseller",
    ];
    let models: Vec<_> = ids
        .iter()
        .map(|id| json!({
            "id": id, "name": id, "context_window": 272000, "max_context_window": 1050000,
            "max_output": 32768, "supports_images": true, "reasoning_efforts": ["low"], "listed": true,
        }))
        .collect();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("siwc-models.json"),
        json!({"identity": "client:me", "fetchedAt": 5, "models": models}).to_string(),
    )
    .unwrap();
    let endpoints = Endpoints::loopback(&server.url).unwrap();
    let catalog = Catalog::new(home.path()).with_endpoints(endpoints.clone());
    // The registry read for the Command Code list also gives the prices.
    catalog.refresh_command_code().await.unwrap();
    assert!(!catalog.refresh_openai_prices().await.unwrap());
    let asked = |server: &FakeServer| {
        server
            .take()
            .iter()
            .filter(|request| request.path == "/registry")
            .count()
    };
    assert_eq!(asked(&server), 1);

    let mut usage = Usage {
        input: 200_000,
        cache_read: 70_000,
        cache_write: 2_000,
        output: 10_000,
        reasoning: 5_000,
    };
    let accounts = Accounts {
        keys: [ApiKeyKind::CommandCode, ApiKeyKind::OpenAi].into(),
        chatgpt_identity: Some("client:me".into()),
    };
    let check = |catalog: &Catalog, usage: &mut Usage, command_code: bool| {
        let snapshot = catalog.snapshot(&Settings::default(), &accounts);
        let cost = |provider: &str, id: &str, usage: &Usage| {
            snapshot.find(provider, id).unwrap().cost_usd(usage, None)
        };
        usage.input = 200_000;
        usage.cache_write = 2_000;
        assert!((cost("openai-codex", "gpt-6.2-astra", usage).unwrap() - 2.048).abs() < 1e-9);
        assert!((cost("openai-codex", "gpt-next", usage).unwrap() - 0.7785).abs() < 1e-9);
        if command_code {
            assert!((cost("command-code", "gpt-next", usage).unwrap() - 0.7785).abs() < 1e-9);
            // A Claude route does not take OpenAI's rates.
            assert_eq!(cost("command-code-claude", "gpt-next-claude", usage), None);
        }
        let gp = catalog.chatgpt_pricing("gpt-next").unwrap();
        assert!((gp.cost_usd(usage, None).unwrap() - 0.7785).abs() < 1e-9);
        // The per-token API route does not take them either, whose models stay the bundled ones.
        assert!(snapshot.find("openai", "gpt-next").is_none());
        assert_eq!(cost("openai-codex", "gpt-no-cache-write", usage), None);
        for id in &ids[3..] {
            assert_eq!(cost("openai-codex", id, usage), None, "{id}");
        }
        // The cached tokens count toward the long-prompt rates.
        usage.input = 200_001;
        assert!((cost("openai-codex", "gpt-next", usage).unwrap() - 1.482006).abs() < 1e-9);
        usage.cache_write = 0;
        let unwritten = cost("openai-codex", "gpt-no-cache-write", usage).unwrap();
        assert!((unwritten - 0.771003).abs() < 1e-9, "{unwritten}");
    };
    check(&catalog, &mut usage, true);
    // Kept in the data folder for the next start.
    check(&Catalog::new(home.path()), &mut usage, true);

    // Only ChatGPT's list: the registry is asked for the prices themselves, and once a model
    // has been looked up it is not asked again.
    let alone = tempfile::tempdir().unwrap();
    std::fs::copy(
        home.path().join("siwc-models.json"),
        alone.path().join("siwc-models.json"),
    )
    .unwrap();
    let catalog = Catalog::new(alone.path()).with_endpoints(endpoints);
    assert!(catalog.refresh_openai_prices().await.unwrap());
    assert!(!catalog.refresh_openai_prices().await.unwrap());
    assert_eq!(asked(&server), 1);
    check(&catalog, &mut usage, false);

    // A failed read keeps the rates already known.
    let failing = FakeServer::start(|_| Reply::status(500)).await;
    let mut list: Value =
        serde_json::from_slice(&std::fs::read(alone.path().join("siwc-models.json")).unwrap())
            .unwrap();
    list["models"].as_array_mut().unwrap().push(json!({
        "id": "gpt-newer", "name": "gpt-newer", "context_window": 272000, "max_context_window": 272000,
        "max_output": 32768, "supports_images": true, "reasoning_efforts": ["low"], "listed": true,
    }));
    std::fs::write(alone.path().join("siwc-models.json"), list.to_string()).unwrap();
    let catalog =
        Catalog::new(alone.path()).with_endpoints(Endpoints::loopback(&failing.url).unwrap());
    assert!(catalog.refresh_openai_prices().await.is_err());
    check(&catalog, &mut usage, false);
}

#[test]
fn the_account_list_is_used_only_for_the_signed_in_account() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("siwc-models.json"),
        json!({"identity": "client:me", "fetchedAt": 5, "models": [{
            "id": "gpt-new", "name": "GPT New", "context_window": 400000, "max_context_window": 500000,
            "max_output": 32768, "supports_images": true, "reasoning_efforts": ["low", "high"], "listed": true,
        }]})
        .to_string(),
    )
    .unwrap();
    let catalog = Catalog::new(home.path());
    let settings = Settings::default();
    let mine = Accounts {
        chatgpt_identity: Some("client:me".into()),
        ..Accounts::default()
    };
    let snapshot = catalog.snapshot(&settings, &mine);
    let model = snapshot.find("openai-codex", "gpt-new").unwrap();
    assert_eq!(model.context_window, 400_000);
    let mut expanded = settings.clone();
    expanded
        .context_limits
        .models
        .insert(model.value(), Some(1_000_000));
    assert_eq!(model.model_ref(None, &expanded).context_window, 500_000);
    assert_eq!(snapshot.to_json()["models"][0]["maxContextWindow"], 500_000);
    assert!(snapshot.find("openai-codex", "gpt-6-luna").is_none());
    let other = Accounts {
        chatgpt_identity: Some("client:someone".into()),
        ..Accounts::default()
    };
    assert!(
        catalog
            .snapshot(&settings, &other)
            .find("openai-codex", "gpt-new")
            .is_none()
    );
    assert_eq!(catalog.fetched_at("openai-codex"), Some(5));
}

#[tokio::test]
async fn lists_are_read_without_sending_the_key_elsewhere() {
    let key = "fake-opencode-key";
    let server = FakeServer::start(|request| match request.path.as_str() {
        "/opencode/models" => Reply::json(json!({"data": [{"id": "glm-5.3"}, {"id": "brand-new"}, {"id": "not-in-registry"}]})),
        "/registry" => Reply::json(json!({
            "opencode-go": {"id": "opencode-go", "npm": "@ai-sdk/openai-compatible",
                "api": "https://opencode.ai/inference/go/openai/v1", "models": {
                "brand-new": {"id": "brand-new", "name": "Brand New", "tool_call": true, "reasoning": true,
                    "reasoning_options": [{"type": "effort", "values": ["none", "low", "high"]}],
                    "limit": {"context": 200000, "output": 64000},
                    "modalities": {"input": ["text", "image"], "output": ["text"]},
                    "cost": {"input": 1, "output": 2}},
                "glm-5.3": {"id": "glm-5.3"},
            }},
            "commandcode": {"id": "commandcode", "api": "https://api.commandcode.ai/provider/v1",
                "models": {"a/model": {"id": "a/model", "limit": {"context": 100000, "output": 20000}}}},
        })),
        "/command-code/models" => Reply::json(json!({"data": [
            {"id": "a/model", "name": "A", "context_length": 100000, "supported_endpoints": ["/chat/completions"]},
            {"id": "b", "name": "B", "context_length": 100000, "supported_endpoints": ["/messages"], "max_output_tokens": 4000},
            {"id": "c", "name": "C", "context_length": 100000, "supported_endpoints": ["/embeddings"]},
        ]})),
        _ => Reply::status(404),
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let catalog =
        Catalog::new(home.path()).with_endpoints(Endpoints::loopback(&server.url).unwrap());
    assert!(catalog.refresh_opencode_go(key).await.unwrap());
    assert!(catalog.refresh_command_code().await.unwrap());
    for request in server.take() {
        if request.path == "/opencode/models" {
            assert_eq!(
                request.header("authorization"),
                Some("Bearer fake-opencode-key")
            );
        } else {
            assert!(!format!("{request:?}").contains(key), "{request:?}");
        }
    }
    let settings = Settings::default();
    let both = accounts(&[ApiKeyKind::OpencodeGo, ApiKeyKind::CommandCode]);
    let check = |catalog: &Catalog| {
        let snapshot = catalog.snapshot(&settings, &both);
        let ids: Vec<&str> = snapshot
            .models
            .iter()
            .filter(|m| m.provider == "opencode-go")
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(ids, ["glm-5.3", "brand-new"]);
        let new = snapshot.find("opencode-go", "brand-new").unwrap();
        assert_eq!(new.reasoning_efforts, ["off", "low", "high"]);
        assert_eq!((new.api, new.supports_images), (Api::Chat, true));
        assert_eq!(
            snapshot.find("command-code", "a/model").unwrap().max_output,
            20_000
        );
        assert_eq!(
            snapshot
                .find("command-code-claude", "b")
                .unwrap()
                .max_output,
            4_000
        );
    };
    check(&catalog);
    // Cached in the data folder, and read back by a new instance.
    check(&Catalog::new(home.path()));
    // Without automatic updates only the bundled models show.
    let manual = Settings {
        model_auto_update: false,
        ..Settings::default()
    };
    let snapshot = catalog.snapshot(&manual, &both);
    assert!(snapshot.find("opencode-go", "brand-new").is_none());
    assert!(snapshot.find("opencode-go", "deepseek-v4-pro").is_some());
}

#[tokio::test]
async fn a_failed_read_keeps_the_last_list() {
    let server = FakeServer::start(|request| match request.path.as_str() {
        "/command-code/models" => Reply::json(json!({"data": []})),
        "/opencode/models" => Reply::status(401),
        _ => Reply::status(500),
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let cached = json!({"models": [{"id": "kept", "name": "K", "contextWindow": 1000, "endpoint": "chat"}], "checkedAt": 7});
    std::fs::write(
        home.path().join("command-code-models.json"),
        cached.to_string(),
    )
    .unwrap();
    let catalog =
        Catalog::new(home.path()).with_endpoints(Endpoints::loopback(&server.url).unwrap());
    let error = catalog.refresh_command_code().await.unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("Command Code のモデル一覧を取得できませんでした"),
        "{error}"
    );
    let status = catalog.command_code_status();
    assert!(status.failed && status.checked_at == Some(7));
    let error = catalog.refresh_opencode_go("fake-key").await.unwrap_err();
    assert!(
        error.to_string().contains("HTTP 401") && !error.to_string().contains("fake-key"),
        "{error}"
    );
    let snapshot = catalog.snapshot(&Settings::default(), &accounts(&[ApiKeyKind::CommandCode]));
    assert!(snapshot.find("command-code", "kept").is_some());
    let saved: Value = serde_json::from_slice(
        &std::fs::read(home.path().join("command-code-models.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved, cached);
}

#[test]
fn list_endpoints_cannot_point_elsewhere() {
    assert!(Endpoints::loopback("https://example.com").is_err());
    assert!(Endpoints::loopback("http://localhost.evil.example").is_err());
}

#[test]
fn local_llm_overrides_apply_in_catalog() {
    use ad_config::settings::LocalLlmThinking;
    let home = tempfile::tempdir().unwrap();
    let catalog = Catalog::new(home.path());
    let settings = Settings {
        local_llm: LocalLlmSettings {
            base_url: Some("http://127.0.0.1:11434/v1".into()),
            models: vec![LocalModel {
                id: "qwen3:8b".into(),
                context_window: Some(32_768),
                max_tokens: None,
                timings_per_token: false,
            }],
            context_window: Some(16_384),
            max_output: Some(2_048),
            thinking: LocalLlmThinking::Qwen,
            supports_images: false,
            ..LocalLlmSettings::default()
        },
        ..Settings::default()
    };
    let snapshot = catalog.snapshot(&settings, &accounts(&[]));
    let model = snapshot.find("local-llm", "qwen3:8b").unwrap();
    assert_eq!(model.context_window, 16_384);
    assert_eq!(model.max_output, 2_048);
    assert!(!model.supports_images);
    assert_eq!(model.reasoning_efforts, ["off", "high"]);

    let mut capped = settings.clone();
    capped.local_llm.context_window = Some(128_000);
    capped
        .context_limits
        .models
        .insert(model.value(), Some(272_000));
    let local = catalog.snapshot(&capped, &accounts(&[]));
    let small = local.find_value(&model.value()).unwrap();
    assert_eq!(small.max_context_window, 32_768);
    assert_eq!(small.model_ref(None, &capped).context_window, 32_768);
    capped
        .context_limits
        .models
        .insert(model.value(), Some(4096));
    let limited = small.model_ref(None, &capped);
    assert_eq!((limited.context_window, limited.max_output), (4096, 1024));

    let effort_settings = Settings {
        local_llm: LocalLlmSettings {
            thinking: LocalLlmThinking::ReasoningEffort,
            max_output: None,
            ..settings.local_llm.clone()
        },
        ..Settings::default()
    };
    let model = catalog
        .snapshot(&effort_settings, &accounts(&[]))
        .find("local-llm", "qwen3:8b")
        .unwrap()
        .clone();
    assert_eq!(model.reasoning_efforts, ["off", "low", "medium", "high"]);
    assert_eq!(model.max_output, 4_096);

    let mut wide = effort_settings;
    wide.local_llm.context_window = None;
    wide.local_llm.models[0].context_window = Some(262_144);
    let snapshot = catalog.snapshot(&wide, &accounts(&[]));
    let model = snapshot.find("local-llm", "qwen3:8b").unwrap();
    assert_eq!(model.model_ref(None, &wide).max_output, 32_768);
}
