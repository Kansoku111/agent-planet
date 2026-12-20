mod support;

use ad_config::local_llm::{self, LocalLlmError};
use ad_config::{ApiKeyKind, Catalog, CredentialFile, Settings, SettingsStore};
use serde_json::json;
use support::{FakeServer, Reply};

const KEY: &str = "local-test-key-123456";

#[tokio::test]
async fn connecting_saves_the_listed_models_and_removing_forgets_them() {
    let server = FakeServer::start(|_| {
        Reply::json(json!({"data": [
            {"id": "qwen3:8b", "context_length": 40960},
            {"id": "plain"},
        ]}))
    })
    .await;
    let folder = tempfile::tempdir().unwrap();
    let (settings, _) = SettingsStore::open(folder.path(), Settings::default()).unwrap();
    let credentials = CredentialFile::new(folder.path());

    let typed = format!("  {KEY}  ");
    let address = format!("{}/v1/", server.url);
    let connected = local_llm::connect(&settings, &credentials, &address, Some(&typed))
        .await
        .unwrap();
    let request = server.take().remove(0);
    assert_eq!(
        (request.method.as_str(), request.path.as_str()),
        ("GET", "/v1/models")
    );
    assert_eq!(
        request.header("authorization"),
        Some(&*format!("Bearer {KEY}"))
    );
    assert_eq!(connected.models.len(), 2);
    let saved = &connected.settings.current.local_llm;
    assert_eq!(
        saved.base_url.as_deref(),
        Some(&*format!("{}/v1", server.url))
    );
    assert_eq!(saved.models, connected.models);
    assert_eq!(
        credentials.local_llm_key(&address).unwrap().as_deref(),
        Some(KEY)
    );
    let text = std::fs::read_to_string(settings.path()).unwrap();
    assert!(!text.contains(KEY), "the key is not a setting");

    let catalog = Catalog::new(folder.path());
    let offered = catalog.snapshot(&settings.get(), &Default::default());
    let model = offered.find("local-llm", "qwen3:8b").unwrap();
    assert_eq!(model.context_window, 40960);

    // Reconnecting without typing uses the saved key and keeps local preferences.
    settings
        .update(&json!({
            "localLlm": {
                "builtinMcp": true,
                "customInstructions": "短く答えて",
                "ptcInstructions": "まとめて呼ぶ",
                "thinking": "qwen",
                "thinkingReplayChars": 400,
                "temperature": 0.4,
            }
        }))
        .unwrap();
    local_llm::connect(&settings, &credentials, &address, None)
        .await
        .unwrap();
    let request = server.take().remove(0);
    assert_eq!(
        request.header("authorization"),
        Some(&*format!("Bearer {KEY}"))
    );
    assert!(settings.get().local_llm.builtin_mcp);
    assert_eq!(settings.get().local_llm.custom_instructions, "短く答えて");
    assert_eq!(settings.get().local_llm.ptc_instructions, "まとめて呼ぶ");
    assert!(
        settings
            .update(&json!({"localLlm": {"ptcInstructions": 1}}))
            .is_err()
    );
    assert_eq!(
        settings.get().local_llm.thinking,
        ad_config::settings::LocalLlmThinking::Qwen
    );
    assert_eq!(settings.get().local_llm.temperature, Some(0.4));
    assert_eq!(settings.get().local_llm.thinking_replay_chars, Some(400));
    assert!(
        settings
            .update(&json!({"localLlm": {"thinkingReplayChars": "all"}}))
            .is_err()
    );

    let removed = local_llm::remove(&settings, &credentials).unwrap();
    assert_eq!(removed.current.local_llm.base_url, None);
    assert!(removed.current.local_llm.models.is_empty());
    assert!(removed.current.local_llm.builtin_mcp);
    assert_eq!(removed.current.local_llm.custom_instructions, "短く答えて");
    assert!(!credentials.has_api_key(ApiKeyKind::LocalLlm).unwrap());
}

#[tokio::test]
async fn a_saved_key_never_goes_to_another_server() {
    let list = || Reply::json(json!({"data": [{"id": "plain"}]}));
    let first = FakeServer::start(move |_| list()).await;
    // Same host, another port: another program, so another server.
    let second = FakeServer::start(move |_| list()).await;
    let locked = FakeServer::start(|_| Reply::status(401)).await;
    let folder = tempfile::tempdir().unwrap();
    let (settings, _) = SettingsStore::open(folder.path(), Settings::default()).unwrap();
    let credentials = CredentialFile::new(folder.path());
    let url = |server: &FakeServer| format!("{}/v1", server.url);
    local_llm::connect(&settings, &credentials, &url(&first), Some(KEY))
        .await
        .unwrap();

    // A failed attempt keeps the working setup, key included.
    let error = local_llm::connect(&settings, &credentials, &url(&locked), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("別の接続先"), "{error}");
    assert!(!error.contains(KEY));
    assert_eq!(locked.requests()[0].header("authorization"), None);
    assert_eq!(settings.get().local_llm.base_url, Some(url(&first)));
    assert!(credentials.local_llm_key(&url(&first)).unwrap().is_some());

    let moved = local_llm::connect(&settings, &credentials, &url(&second), None)
        .await
        .unwrap();
    assert!(moved.forgot_key);
    assert_eq!(second.take()[0].header("authorization"), None);
    assert!(!credentials.has_api_key(ApiKeyKind::LocalLlm).unwrap());

    let typed = local_llm::connect(&settings, &credentials, &url(&second), Some("second-key"))
        .await
        .unwrap();
    assert!(!typed.forgot_key);
    second.take();
    let again = local_llm::connect(&settings, &credentials, &url(&second), None)
        .await
        .unwrap();
    assert!(!again.forgot_key);
    assert_eq!(
        second.take()[0].header("authorization"),
        Some("Bearer second-key")
    );
}

#[tokio::test]
async fn named_keys_stay_with_their_own_endpoint_after_restart() {
    let list = || Reply::json(json!({"data":[{"id":"same"}]}));
    let a = FakeServer::start(move |_| list()).await;
    let b = FakeServer::start(move |_| list()).await;
    let folder = tempfile::tempdir().unwrap();
    let (settings, _) = SettingsStore::open(folder.path(), Settings::default()).unwrap();
    let keys = CredentialFile::new(folder.path());
    local_llm::save_connection(&settings, &keys, None, "first", &a.url, Some(KEY)).unwrap();
    let id = local_llm::save_connection(
        &settings,
        &keys,
        None,
        "second",
        &b.url,
        Some("another-key"),
    )
    .unwrap();
    assert!(local_llm::save_connection(&settings, &keys, None, "duplicate", &b.url, None).is_err());
    let (settings, _) = SettingsStore::open(folder.path(), Settings::default()).unwrap();
    assert!(
        !serde_json::to_string(&*settings.get())
            .unwrap()
            .contains("another-key")
    );
    local_llm::refresh(&settings, &keys).await.unwrap();
    assert_eq!(
        a.take()[0].header("authorization"),
        Some(&*format!("Bearer {KEY}"))
    );
    assert_eq!(
        b.take()[0].header("authorization"),
        Some("Bearer another-key")
    );
    assert!(keys.connection_key(&id, &a.url).unwrap().is_none());
    local_llm::remove(&settings, &keys).unwrap();
    assert_eq!(
        keys.connection_key(&id, &b.url).unwrap().as_deref(),
        Some("another-key")
    );
    let new_id = local_llm::save_connection(&settings, &keys, None, "third", &a.url, None).unwrap();
    assert_ne!(new_id, "main");
}

#[tokio::test]
async fn nothing_is_saved_when_the_server_gives_no_list() {
    let server = FakeServer::start(|_| Reply::status(401)).await;
    let folder = tempfile::tempdir().unwrap();
    let (settings, _) = SettingsStore::open(folder.path(), Settings::default()).unwrap();
    let credentials = CredentialFile::new(folder.path());
    let address = format!("{}/v1", server.url);

    let error = local_llm::connect(&settings, &credentials, &address, Some(KEY))
        .await
        .unwrap_err();
    assert!(matches!(error, LocalLlmError::Server(_)), "{error:?}");
    assert!(!error.to_string().contains(KEY));
    assert_eq!(settings.get().local_llm.base_url, None);
    assert!(!credentials.has_api_key(ApiKeyKind::LocalLlm).unwrap());
    assert!(!settings.path().exists());

    // A key with a line break is refused before anything is sent.
    server.take();
    let error = local_llm::connect(&settings, &credentials, &address, Some("two\nlines"))
        .await
        .unwrap_err();
    assert!(matches!(error, LocalLlmError::Credentials(_)), "{error:?}");
    assert!(server.requests().is_empty());

    let error = local_llm::connect(&settings, &credentials, "localhost:1", None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("http://"), "{error}");
}
