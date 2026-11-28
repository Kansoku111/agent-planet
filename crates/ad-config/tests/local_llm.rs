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
        credentials
            .api_key(ApiKeyKind::LocalLlm)
            .unwrap()
            .as_deref(),
        Some(KEY)
    );
    let text = std::fs::read_to_string(settings.path()).unwrap();
    assert!(!text.contains(KEY), "the key is not a setting");

    let catalog = Catalog::new(folder.path());
    let offered = catalog.snapshot(&settings.get(), &Default::default());
    let model = offered.find("local-llm", "qwen3:8b").unwrap();
    assert_eq!(model.context_window, 40960);

    // Reconnecting without typing uses the saved key.
    local_llm::connect(&settings, &credentials, &address, None)
        .await
        .unwrap();
    let request = server.take().remove(0);
    assert_eq!(
        request.header("authorization"),
        Some(&*format!("Bearer {KEY}"))
    );

    let removed = local_llm::remove(&settings, &credentials).unwrap();
    assert_eq!(removed.current.local_llm.base_url, None);
    assert!(removed.current.local_llm.models.is_empty());
    assert!(!credentials.has_api_key(ApiKeyKind::LocalLlm).unwrap());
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
