//! Credentials. Every key and token here is a made-up test value.

use std::sync::Arc;
use std::time::Duration;

use ad_config::credentials::{ApiKeyKind, CREDENTIALS_FILE, CredentialError, CredentialFile};
use ad_provider_openai::auth::{
    ApiKeySource as _, ChatGptCredential, ClientRegistration, CredentialStore,
};
use serde_json::json;

const FAKE_KEY: &str = "sk-ant-api03-fake-test-value-0001";

#[test]
fn keys_are_saved_masked_and_removed() {
    let home = tempfile::tempdir().unwrap();
    let file = CredentialFile::new(home.path());
    assert_eq!(file.api_key(ApiKeyKind::Anthropic).unwrap(), None);
    assert!(!file.path().exists(), "reading creates nothing");
    file.set_api_key(ApiKeyKind::Anthropic, &format!("  {FAKE_KEY}  "))
        .unwrap();
    file.set_local_llm_key("http://127.0.0.1:1/v1", "short")
        .unwrap();
    assert_eq!(
        file.api_key(ApiKeyKind::Anthropic).unwrap().as_deref(),
        Some(FAKE_KEY)
    );
    let masked = file.masked_keys().unwrap();
    assert_eq!(masked[&ApiKeyKind::Anthropic], "sk-ant-…0001");
    assert_eq!(masked[&ApiKeyKind::LocalLlm], "••••");
    let text = std::fs::read_to_string(home.path().join(CREDENTIALS_FILE)).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["version"],
        1
    );
    assert!(!format!("{file:?}").contains("sk-ant"));
    file.remove_api_key(ApiKeyKind::Anthropic).unwrap();
    assert_eq!(file.api_key(ApiKeyKind::Anthropic).unwrap(), None);
    assert!(file.has_api_key(ApiKeyKind::LocalLlm).unwrap());
}

#[tokio::test]
async fn the_local_key_is_given_out_for_its_own_server_only() {
    let home = tempfile::tempdir().unwrap();
    let file = Arc::new(CredentialFile::new(home.path()));
    assert!(matches!(
        file.set_api_key(ApiKeyKind::LocalLlm, "fake-local"),
        Err(CredentialError::NeedsServer)
    ));
    assert!(matches!(
        file.set_local_llm_key("not a url", "fake-local"),
        Err(CredentialError::NeedsServer)
    ));
    file.set_local_llm_key("http://llm.example:8080/v1", " fake-local ")
        .unwrap();
    for same in [
        "http://llm.example:8080/v1",
        "http://LLM.example:8080/another/path/",
    ] {
        let key = file.local_llm_key(same).unwrap();
        assert_eq!(key.as_deref(), Some("fake-local"), "{same}");
    }
    for other in [
        "http://llm.example:8081/v1",
        "http://llm.example/v1",
        "https://llm.example:8080/v1",
        "http://other.example:8080/v1",
        "http://llm.example.evil.example:8080/v1",
        "not a url",
    ] {
        assert_eq!(file.local_llm_key(other).unwrap(), None, "{other}");
    }
    // The ways to read a key without naming a server give nothing.
    assert!(file.has_api_key(ApiKeyKind::LocalLlm).unwrap());
    assert_eq!(file.api_key(ApiKeyKind::LocalLlm).unwrap(), None);
    let source = file.api_key_source(ApiKeyKind::LocalLlm);
    assert_eq!(source.api_key().await.unwrap(), None);

    file.remove_api_key(ApiKeyKind::LocalLlm).unwrap();
    assert!(!file.has_api_key(ApiKeyKind::LocalLlm).unwrap());
    let text = std::fs::read_to_string(file.path()).unwrap();
    assert!(!text.contains("llm.example"), "{text}");
}

#[test]
fn keys_that_cannot_be_right_are_refused_without_being_quoted() {
    let home = tempfile::tempdir().unwrap();
    let file = CredentialFile::new(home.path());
    for (kind, key) in [
        (ApiKeyKind::Anthropic, "sk-ant-oat01-fake-subscription"),
        (ApiKeyKind::Anthropic, "apikey_fake"),
        (ApiKeyKind::AnthropicAdmin, "wrkspc_fake"),
        (ApiKeyKind::DeepSeek, "fake key with spaces"),
        (ApiKeyKind::OpenAi, "   "),
    ] {
        let error = file.set_api_key(kind, key).unwrap_err();
        assert!(!error.to_string().contains("fake"), "{error}");
    }
    assert!(!file.path().exists());
}

#[test]
fn a_damaged_credential_file_is_never_overwritten() {
    let home = tempfile::tempdir().unwrap();
    let file = CredentialFile::new(home.path());
    for damaged in [
        "\0\0\0\0".to_owned(),
        // A type error: serde's own message would quote the value.
        json!({"version": 1, "apiKeys": "sk-fake-secret-in-wrong-place"}).to_string(),
    ] {
        std::fs::write(file.path(), &damaged).unwrap();
        for result in [
            file.api_key(ApiKeyKind::OpenAi).map(|_| ()),
            file.set_api_key(ApiKeyKind::OpenAi, "sk-fake-new"),
            file.remove_api_key(ApiKeyKind::OpenAi),
        ] {
            let error = result.unwrap_err();
            assert!(matches!(error, CredentialError::Corrupt { .. }), "{error}");
            assert!(!error.to_string().contains("secret"), "{error}");
            assert!(!format!("{error:?}").contains("secret"), "{error:?}");
        }
        assert_eq!(std::fs::read_to_string(file.path()).unwrap(), damaged);
    }
    // Only the user's request moves it away.
    let backup = file.set_aside_corrupt().unwrap().unwrap();
    assert!(backup.exists() && !file.path().exists());
    file.set_api_key(ApiKeyKind::OpenAi, "sk-fake-new").unwrap();
    assert_eq!(file.set_aside_corrupt().unwrap(), None);
}

#[test]
fn a_newer_format_is_left_alone() {
    let home = tempfile::tempdir().unwrap();
    let file = CredentialFile::new(home.path());
    let newer = json!({"version": 2, "apiKeys": {}}).to_string();
    std::fs::write(file.path(), &newer).unwrap();
    assert!(matches!(
        file.set_api_key(ApiKeyKind::OpenAi, "sk-fake"),
        Err(CredentialError::Newer { .. })
    ));
    assert_eq!(std::fs::read_to_string(file.path()).unwrap(), newer);
}

fn sign_in() -> ChatGptCredential {
    ChatGptCredential {
        issuer: "https://issuer.invalid".into(),
        subject: "subject-1".into(),
        email: Some("test@example.invalid".into()),
        client_id: "client-1".into(),
        access_token: Some("fake-access".into()),
        refresh_token: Some("fake-refresh".into()),
        expires_at: Some("2099-01-01T00:00:00Z".into()),
        scopes: vec![ad_provider_openai::auth::SIWC_PLAN_SCOPE.into()],
        ..ChatGptCredential::default()
    }
}

#[tokio::test]
async fn the_chatgpt_sign_in_is_stored_beside_the_keys() {
    let home = tempfile::tempdir().unwrap();
    let file = Arc::new(CredentialFile::new(home.path()));
    file.set_api_key(ApiKeyKind::OpenAi, "sk-fake-openai")
        .unwrap();
    let store: Arc<dyn CredentialStore> = file.clone();
    assert!(store.load().await.unwrap().is_none());
    store.save(&sign_in()).await.unwrap();
    let registration = ClientRegistration {
        ext_agent_host_id: Some("urn:uuid:test".into()),
        client_id: Some("client-1".into()),
    };
    store.save_registration(&registration).await.unwrap();
    assert_eq!(store.load().await.unwrap(), Some(sign_in()));
    assert_eq!(store.load_registration().await.unwrap(), registration);
    assert_eq!(
        file.api_key(ApiKeyKind::OpenAi).unwrap().as_deref(),
        Some("sk-fake-openai")
    );
    let account = file.chatgpt_account().unwrap();
    assert!(account.signed_in && account.plan_enabled && account.official);
    assert_eq!(account.email.as_deref(), Some("test@example.invalid"));
    store.save(&sign_in().without_tokens()).await.unwrap();
    assert!(!file.chatgpt_account().unwrap().signed_in);

    let source = file.api_key_source(ApiKeyKind::OpenAi);
    file.set_api_key(ApiKeyKind::OpenAi, "sk-fake-changed")
        .unwrap();
    assert_eq!(
        source.api_key().await.unwrap().as_deref(),
        Some("sk-fake-changed")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sign_in_lock_holds_across_instances() {
    let home = tempfile::tempdir().unwrap();
    let first = CredentialFile::new(home.path());
    let second = Arc::new(CredentialFile::new(home.path()));
    let held = first.lock().await.unwrap();
    let waiter = tokio::spawn(async move { second.lock().await.map(drop) });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiter.is_finished(), "a second lock must wait");
    // Keys can still be saved while a refresh holds the lock.
    first
        .set_api_key(ApiKeyKind::DeepSeek, "fake-deepseek")
        .unwrap();
    drop(held);
    tokio::time::timeout(Duration::from_secs(10), waiter)
        .await
        .expect("released")
        .unwrap()
        .unwrap();
}

#[test]
fn parallel_writers_do_not_lose_each_other() {
    let home = tempfile::tempdir().unwrap();
    std::thread::scope(|scope| {
        for kind in ApiKeyKind::ALL {
            let home = home.path();
            scope.spawn(move || {
                let value = if kind == ApiKeyKind::Anthropic {
                    FAKE_KEY
                } else {
                    "fake-value"
                };
                let file = CredentialFile::new(home);
                if kind == ApiKeyKind::LocalLlm {
                    file.set_local_llm_key("http://127.0.0.1:1/v1", value)
                        .unwrap();
                } else {
                    file.set_api_key(kind, value).unwrap();
                }
            });
        }
    });
    assert_eq!(
        CredentialFile::new(home.path())
            .masked_keys()
            .unwrap()
            .len(),
        ApiKeyKind::ALL.len()
    );
}
