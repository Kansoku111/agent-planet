//! Credentials and the import from the old app. Every key and token here is a
//! made-up test value.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ad_config::credentials::{ApiKeyKind, CREDENTIALS_FILE, CredentialError, CredentialFile};
use ad_config::legacy::{self, ImportError};
use ad_config::settings::Settings;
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
fn an_imported_local_key_stays_with_the_old_server() {
    let old = old_home("refs:\n  LOCAL_LLM_API_KEY: fake-old-local\n");
    let home = tempfile::tempdir().unwrap();
    let file = CredentialFile::new(home.path());

    // Without the old settings the server is unknown, so nothing is copied.
    let report = legacy::import_credentials(old.path(), &file).unwrap();
    assert!(report.local_llm_server_unknown && report.imported.is_empty());
    assert!(!file.has_api_key(ApiKeyKind::LocalLlm).unwrap());
    assert!(report.summary().join(" ").contains("接続先がわからない"));

    let settings = json!({"localLlm": {"baseURL": "http://192.0.2.7:1234/v1", "models": []}});
    std::fs::write(old.path().join("settings.json"), settings.to_string()).unwrap();
    let before = contents(old.path());
    let report = legacy::import_credentials(old.path(), &file).unwrap();
    assert_eq!(report.imported, [ApiKeyKind::LocalLlm]);
    assert!(!report.local_llm_server_unknown);
    assert_eq!(
        file.local_llm_key("http://192.0.2.7:1234/v1")
            .unwrap()
            .as_deref(),
        Some("fake-old-local")
    );
    assert_eq!(
        file.local_llm_key("http://192.0.2.8:1234/v1").unwrap(),
        None
    );

    // A key already here is left as it is.
    file.set_local_llm_key("http://127.0.0.1:1/v1", "fake-new-local")
        .unwrap();
    let report = legacy::import_credentials(old.path(), &file).unwrap();
    assert_eq!(report.kept, [ApiKeyKind::LocalLlm]);
    assert_eq!(
        file.local_llm_key("http://192.0.2.7:1234/v1").unwrap(),
        None
    );
    assert_eq!(contents(old.path()), before, "the old folder is only read");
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

fn old_home(yaml: &str) -> tempfile::TempDir {
    let old = tempfile::tempdir().unwrap();
    std::fs::create_dir(old.path().join("dsh-home")).unwrap();
    std::fs::write(old.path().join("dsh-home").join(".credentials.yaml"), yaml).unwrap();
    old
}

/// Every file under `root` with its content.
fn contents(root: &Path) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                found.insert(path, bytes);
            }
        }
    }
    found
}

#[test]
fn an_import_copies_only_missing_keys_and_never_the_sign_in() {
    let old = old_home(
        "version: 1\nrefs:\n  ANTHROPIC_API_KEY: sk-ant-api03-fake-old-anthropic\n  DEEPSEEK_API_KEY: \"fake-old-deepseek\"\n  OPENCODE_API_KEY: 'fake old with space'\n  LOCAL_LLM_API_KEY: ''\nrecords:\n  agent-desk/chatgpt-siwc:\n    kind: grant\n    payload: { access_token: fake-old-access, subject: s, email: old@example.invalid }\n",
    );
    let before = contents(old.path());
    let home = tempfile::tempdir().unwrap();
    let file = CredentialFile::new(home.path());
    file.set_api_key(ApiKeyKind::DeepSeek, "fake-new-deepseek")
        .unwrap();

    let report = legacy::import_credentials(old.path(), &file).unwrap();
    assert_eq!(report.imported, [ApiKeyKind::Anthropic]);
    assert_eq!(report.kept, [ApiKeyKind::DeepSeek]);
    assert_eq!(report.rejected, [ApiKeyKind::OpencodeGo]);
    assert!(report.chatgpt_needs_sign_in);
    assert_eq!(
        file.api_key(ApiKeyKind::DeepSeek).unwrap().as_deref(),
        Some("fake-new-deepseek")
    );
    assert!(file.chatgpt().unwrap().is_none());
    let shown = format!("{report:?}{}", report.summary().join(" "));
    assert!(!shown.contains("fake") && !shown.contains('@'), "{shown}");
    assert_eq!(contents(old.path()), before, "the old folder is only read");
}

#[test]
fn an_unreadable_old_file_stays_where_it_is() {
    let old = old_home("refs: [unclosed\n  fake-secret-line");
    let before = contents(old.path());
    let home = tempfile::tempdir().unwrap();
    let file = CredentialFile::new(home.path());
    let error = legacy::import_credentials(old.path(), &file).unwrap_err();
    assert!(matches!(error, ImportError::Unreadable { .. }), "{error}");
    assert!(!format!("{error} {error:?}").contains("secret"));
    assert_eq!(contents(old.path()), before);
    assert!(!file.path().exists());
    // No old credential file at all is simply nothing to import.
    let empty = tempfile::tempdir().unwrap();
    let report = legacy::import_credentials(empty.path(), &file).unwrap();
    assert_eq!(report, Default::default());
}

#[test]
fn old_settings_are_read_with_my_pc_moved() {
    let old = tempfile::tempdir().unwrap();
    let old_pc = old.path().join("my-pc").to_string_lossy().into_owned();
    let saved = json!({
        "workspaces": [old_pc, "C:\\work"], "lastWorkspace": old_pc,
        "projectNames": {&old_pc: "My PC"}, "projectColors": {&old_pc: 3},
        "fastMode": {},
    });
    std::fs::write(old.path().join("settings.json"), saved.to_string()).unwrap();
    std::fs::write(old.path().join("claude-instructions.md"), "指示").unwrap();
    let before = contents(old.path());
    let new = tempfile::tempdir().unwrap();
    let new_pc = new.path().join("my-pc").to_string_lossy().into_owned();
    let read = legacy::read_settings(old.path(), new.path(), &Settings::default())
        .unwrap()
        .unwrap();
    assert!(read.unusable_keys.is_empty());
    assert_eq!(
        read.settings.workspaces,
        [new_pc.clone(), "C:\\work".into()]
    );
    assert_eq!(
        read.settings.last_workspace.as_deref(),
        Some(new_pc.as_str())
    );
    assert_eq!(read.settings.project_names[&new_pc], "My PC");
    assert_eq!(read.settings.project_colors[&new_pc], 3);
    assert!(read.settings.other.is_empty());
    assert_eq!(
        legacy::claude_instructions_file(old.path())
            .unwrap()
            .as_deref(),
        Some("指示")
    );
    assert_eq!(contents(old.path()), before);
    assert!(
        contents(new.path()).is_empty(),
        "nothing is saved by reading"
    );

    std::fs::write(old.path().join("settings.json"), [0u8; 10]).unwrap();
    assert!(legacy::read_settings(old.path(), new.path(), &Settings::default()).is_err());
    assert_eq!(
        std::fs::read(old.path().join("settings.json")).unwrap(),
        [0u8; 10]
    );
}
