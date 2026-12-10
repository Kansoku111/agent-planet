//! Token refresh, browser sign-in, sign-out and the model list, against a fake
//! issuer that signs ID tokens with a key made for each test run.

mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ad_core::*;
use ad_provider_openai::auth::{
    AuthEndpoints, AuthError, ChatGptAuth, ChatGptCredential, CredentialStore as _, LoginOptions,
    MemoryCredentialStore,
};
use ad_provider_openai::{ErrorKind, Transport, error_info};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
use serde_json::{Value, json};
use sha2::Digest as _;
use support::*;

#[derive(Clone)]
struct Signer {
    pkcs8: Vec<u8>,
    jwk: Value,
}

impl Signer {
    fn new() -> Self {
        let random = ring::rand::SystemRandom::new();
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
        let pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &random)
                .unwrap();
        // An uncompressed point: 0x04, x, y.
        let point = pair.public_key().as_ref();
        let jwk = json!({ "kty": "EC", "crv": "P-256", "alg": "ES256", "use": "sig", "kid": "test-key",
            "x": URL_SAFE_NO_PAD.encode(&point[1..33]), "y": URL_SAFE_NO_PAD.encode(&point[33..65]) });
        Signer {
            pkcs8: pkcs8.as_ref().to_vec(),
            jwk,
        }
    }

    fn sign(&self, claims: &Value) -> String {
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
        header.kid = Some("test-key".into());
        jsonwebtoken::encode(
            &header,
            claims,
            &jsonwebtoken::EncodingKey::from_ec_der(&self.pkcs8),
        )
        .unwrap()
    }
}

fn claims(issuer: &str, subject: &str, audience: &str) -> Value {
    let now = ad_core::now_ms() / 1000;
    json!({ "iss": issuer, "sub": subject, "aud": audience, "iat": now, "exp": now + 3600,
            "email": "person@example.test", "auth_time": 1 })
}

fn form(body: &str) -> HashMap<String, String> {
    let url = reqwest::Url::parse(&format!("http://form.invalid/?{body}")).unwrap();
    url.query_pairs().into_owned().collect()
}

type TokenReply = Box<dyn Fn(&str, &HashMap<String, String>) -> (u16, Value) + Send + Sync>;

/// A fake issuer that also answers model requests. `token` builds the answer of
/// the token endpoint from the server's origin and the request's form.
async fn issuer(signer: Signer, token: TokenReply) -> Server {
    let token = Arc::new(token);
    let origin = Arc::new(Mutex::new(String::new()));
    let own_origin = origin.clone();
    let server = serve(move |incoming, _| {
        let (signer, token, origin) = (signer.clone(), token.clone(), own_origin.lock().unwrap().clone());
        async move {
            let Incoming::Http(request, stream) = incoming else { return };
            match request.path.as_str() {
                "/.well-known/jwks.json" => reply_json(stream, json!({ "keys": [signer.jwk] })).await,
                "/.well-known/openid-configuration" => {
                    reply_json(stream, json!({ "revocation_endpoint": format!("{origin}/revoke") })).await
                }
                "/revoke" => reply_json(stream, json!({})).await,
                "/api/accounts/oauth/token" => {
                    // Slow enough for concurrent requests to pile up.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let (status, body) = token(&origin, &form(&request.body));
                    reply(stream, status, &[], &body.to_string()).await
                }
                "/v1/responses" => sse(stream, &answer("ok")).await,
                "/v1/models" => reply_json(stream, json!({ "models": [
                    { "slug": "gpt-a", "display_name": "GPT-A", "context_window": 400000, "max_context_window": 500000,
                      "visibility": "list", "input_modalities": ["text"],
                      "supported_reasoning_levels": [{ "effort": "high" }, { "effort": "low" }, { "effort": "minimal" }],
                      "model_messages": { "instructions": "ignored" } },
                    { "slug": "gpt-hidden", "visibility": "hide" },
                ] }))
                .await,
                _ => reply(stream, 404, &[], "{}").await,
            }
        }
    })
    .await;
    *origin.lock().unwrap() = server.origin.clone();
    server
}

fn expired(server: &Server) -> ChatGptCredential {
    let mut credential = credential("access-old", 1);
    credential.issuer = server.origin.clone();
    credential.email = Some("kept@example.test".into());
    credential.expires_at = Some((chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc3339());
    credential
}

fn auth_for(server: &Server, store: &Arc<MemoryCredentialStore>) -> ChatGptAuth {
    ChatGptAuth::with_endpoints(
        store.clone(),
        AuthEndpoints::loopback(server.origin.clone()).unwrap(),
    )
    .unwrap()
}

fn token_set(id_token: Option<String>) -> Value {
    let mut tokens = json!({ "access_token": "access-new", "refresh_token": "refresh-new", "token_type": "Bearer",
        "expires_in": 3600, "scope": "openid offline_access chatgpt.tokens.use.direct" });
    if let Some(id_token) = id_token {
        tokens["id_token"] = json!(id_token);
    }
    tokens
}

#[tokio::test]
async fn an_expiring_token_is_refreshed_once_and_saved() {
    let signer = Signer::new();
    let signing = signer.clone();
    let refreshes = Arc::new(AtomicUsize::new(0));
    let counted = refreshes.clone();
    let server = issuer(
        signer,
        Box::new(move |origin, form| {
            counted.fetch_add(1, Ordering::SeqCst);
            assert_eq!(form["grant_type"], "refresh_token");
            assert_eq!(form["refresh_token"], "test-refresh");
            assert_eq!(form["client_id"], "client-1");
            assert_eq!(form["resource"], "https://api.openai.com/v1");
            (
                200,
                token_set(Some(signing.sign(&claims(origin, "subject-1", "client-1")))),
            )
        }),
    )
    .await;
    let store = Arc::new(MemoryCredentialStore::new(Some(expired(&server))));
    let provider = codex_with(&server, store.clone(), Transport::Http);
    let model = model("openai-codex");
    let (context, options) = (context(), options("s"));
    let (a, b) = tokio::join!(
        run(&provider, &model, &context, &options),
        run(&provider, &model, &context, &options)
    );
    done(&a);
    done(&b);
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    for request in server
        .seen()
        .iter()
        .filter(|s| s.line == "POST /v1/responses")
    {
        assert_eq!(request.headers["authorization"], "Bearer access-new");
    }
    let saved = store.credential().unwrap();
    assert_eq!(saved.access_token.as_deref(), Some("access-new"));
    assert_eq!(saved.refresh_token.as_deref(), Some("refresh-new"));
    assert_eq!(saved.email.as_deref(), Some("person@example.test"));
    assert!(saved.expires_at_ms().unwrap() > ad_core::now_ms() + 3_000_000);
    assert!(saved.plan_enabled());
    // Secrets stay out of debug output.
    let debug = format!("{saved:?}");
    assert!(
        !debug.contains("access-new")
            && !debug.contains("refresh-new")
            && !debug.contains("person@"),
        "{debug}"
    );
}

#[tokio::test]
async fn a_refresh_survives_a_cancelled_request() {
    let signer = Signer::new();
    let server = issuer(signer, Box::new(|_, _| (200, token_set(None)))).await;
    let store = Arc::new(MemoryCredentialStore::new(Some(expired(&server))));
    let provider = codex_with(&server, store.clone(), Transport::Http);
    let cancel = CancellationToken::new();
    let stream = provider
        .stream(
            &model("openai-codex"),
            &context(),
            &options("s"),
            cancel.clone(),
        )
        .await
        .unwrap();
    // Cancel while the token endpoint is still answering: the rotated token
    // must not be lost.
    while server.count("POST /api/accounts/oauth/token") == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cancel.cancel();
    let events = futures::StreamExt::collect::<Vec<_>>(stream).await;
    assert_eq!(failed(&events).stop_reason, StopReason::Aborted);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        store.credential().unwrap().refresh_token.as_deref(),
        Some("refresh-new")
    );
}

#[tokio::test]
async fn a_dead_refresh_token_signs_out_and_is_not_retried() {
    let server = issuer(
        Signer::new(),
        Box::new(|_, _| {
            (
                400,
                json!({ "error": "invalid_grant", "secret": "do-not-show" }),
            )
        }),
    )
    .await;
    let store = Arc::new(MemoryCredentialStore::new(Some(expired(&server))));
    let provider = codex_with(&server, store.clone(), Transport::Http);
    let message = failed(&run(&provider, &model("openai-codex"), &context(), &options("s")).await);
    assert_eq!(
        message.error.as_deref(),
        Some("ChatGPT token HTTP 400: invalid_grant")
    );
    assert_eq!(error_info(&message).unwrap().kind, ErrorKind::Auth);
    let saved = store.credential().unwrap();
    assert!(
        saved.access_token.is_none() && saved.refresh_token.is_none() && saved.id_token.is_none()
    );
    assert_eq!(saved.subject, "subject-1");
    assert_eq!(server.count("POST /api/accounts/oauth/token"), 1);
    assert_eq!(server.count("POST /v1/responses"), 0);

    let message = failed(&run(&provider, &model("openai-codex"), &context(), &options("s")).await);
    assert!(message.error.unwrap().contains("sign in again"));
}

#[tokio::test]
async fn a_temporary_token_failure_keeps_the_sign_in_for_the_next_attempt() {
    let calls = Arc::new(AtomicUsize::new(0));
    let server = issuer(
        Signer::new(),
        Box::new(move |_, _| match calls.fetch_add(1, Ordering::SeqCst) {
            0 => (503, json!({ "error": "temporarily_unavailable" })),
            _ => (200, token_set(None)),
        }),
    )
    .await;
    let store = Arc::new(MemoryCredentialStore::new(Some(expired(&server))));
    let provider = codex_with(&server, store.clone(), Transport::Http);
    let message = failed(&run(&provider, &model("openai-codex"), &context(), &options("s")).await);
    let info = ad_provider_openai::error_info(&message).unwrap();
    assert!(info.retryable, "{info:?} {:?}", message.error);
    assert_eq!(server.count("POST /v1/responses"), 0);
    done(&run(&provider, &model("openai-codex"), &context(), &options("s")).await);
    let saved = store.credential().unwrap();
    // Without a new ID token the identity is carried over.
    assert_eq!(
        (saved.subject.as_str(), saved.email.as_deref()),
        ("subject-1", Some("kept@example.test"))
    );
}

#[tokio::test]
async fn a_refresh_is_kept_when_only_the_signing_keys_cannot_be_fetched() {
    let signer = Signer::new();
    let jwk = signer.jwk.clone();
    let key_fetches = Arc::new(AtomicUsize::new(0));
    let fetched = key_fetches.clone();
    let refreshed = Arc::new(Mutex::new(Vec::new()));
    let sent = refreshed.clone();
    let origin = Arc::new(Mutex::new(String::new()));
    let own_origin = origin.clone();
    let server = serve(move |incoming, _| {
        let (jwk, fetched, sent) = (jwk.clone(), fetched.clone(), sent.clone());
        let (signer, origin) = (signer.clone(), own_origin.lock().unwrap().clone());
        async move {
            let Incoming::Http(request, stream) = incoming else {
                return;
            };
            match request.path.as_str() {
                // The first fetch of the keys fails, as on a passing network failure.
                "/.well-known/jwks.json" => match fetched.fetch_add(1, Ordering::SeqCst) {
                    0 => reply(stream, 503, &[], "{}").await,
                    _ => reply_json(stream, json!({ "keys": [jwk] })).await,
                },
                "/api/accounts/oauth/token" => {
                    let form = form(&request.body);
                    sent.lock().unwrap().push(form["refresh_token"].clone());
                    let number = sent.lock().unwrap().len();
                    let mut tokens =
                        token_set(Some(signer.sign(&claims(&origin, "subject-1", "client-1"))));
                    tokens["refresh_token"] = json!(format!("refresh-{number}"));
                    reply_json(stream, tokens).await
                }
                _ => reply(stream, 404, &[], "{}").await,
            }
        }
    })
    .await;
    *origin.lock().unwrap() = server.origin.clone();
    let before = expired(&server);
    let store = Arc::new(MemoryCredentialStore::new(Some(before.clone())));
    let auth = auth_for(&server, &store);

    let first = auth.credential().await.unwrap();
    assert_eq!(first.refresh_token.as_deref(), Some("refresh-1"));
    let saved = store.credential().unwrap();
    assert_eq!(saved.refresh_token.as_deref(), Some("refresh-1"));
    // The identity already known, and no ID token that was not checked.
    assert_eq!(saved.subject, before.subject);
    assert_eq!(saved.email.as_deref(), Some("kept@example.test"));
    assert_eq!(saved.id_token, before.id_token);

    // The next refresh goes through with the replaced token.
    let mut due = saved.clone();
    due.expires_at = before.expires_at.clone();
    store.save(&due).await.unwrap();
    auth.credential().await.unwrap();
    assert_eq!(*refreshed.lock().unwrap(), ["test-refresh", "refresh-1"]);
    let saved = store.credential().unwrap();
    assert_eq!(saved.refresh_token.as_deref(), Some("refresh-2"));
    assert_eq!(saved.email.as_deref(), Some("person@example.test"));
    assert!(saved.id_token.is_some());
}

#[tokio::test]
async fn a_refresh_for_another_account_or_a_forged_token_is_refused() {
    let forger = Signer::new();
    for (name, subject, audience, key) in [
        ("another account", "subject-2", "client-1", None),
        ("another audience", "subject-1", "client-9", None),
        ("another key", "subject-1", "client-1", Some(forger.clone())),
    ] {
        let signer = Signer::new();
        let signing = key.unwrap_or_else(|| signer.clone());
        let server = issuer(
            signer,
            Box::new(move |origin, _| {
                (
                    200,
                    token_set(Some(signing.sign(&claims(origin, subject, audience)))),
                )
            }),
        )
        .await;
        let before = expired(&server);
        let store = Arc::new(MemoryCredentialStore::new(Some(before.clone())));
        let error = auth_for(&server, &store).credential().await.unwrap_err();
        assert!(matches!(error, AuthError::Invalid(_)), "{name}: {error}");
        if name == "another account" {
            assert!(error.to_string().contains("sign in again"), "{error}");
        }
        assert!(store.credential().unwrap() == before, "{name}");
    }
}

#[tokio::test]
async fn the_plan_scope_is_required() {
    let server = serve(|_, _| async {}).await;
    let mut limited = credential("access", 1);
    limited.scopes = vec!["openid".into()];
    let store = Arc::new(MemoryCredentialStore::new(Some(limited)));
    let error = auth_for(&server, &store).credential().await.unwrap_err();
    assert!(matches!(error, AuthError::PlanNotEnabled));
    let empty = Arc::new(MemoryCredentialStore::default());
    let error = auth_for(&server, &empty).credential().await.unwrap_err();
    assert!(matches!(error, AuthError::SignInRequired));
    assert!(AuthEndpoints::loopback("https://auth.example.com").is_err());
}

#[test]
fn a_saved_grant_of_the_old_app_loads_as_it_is() {
    let grant = json!({ "issuer": "https://auth.openai.com", "subject": "s", "email": null, "client_id": "c",
        "ext_agent_host_id": "urn:uuid:0", "access_token": "a", "refresh_token": "r", "id_token": "i",
        "token_type": "Bearer", "expires_in": 3600, "saved_at": "2026-01-01T00:00:00.000Z",
        "expires_at": "2026-01-01T01:00:00.000Z", "scopes": ["chatgpt.tokens.use.direct"] });
    let credential: ChatGptCredential = serde_json::from_value(grant).unwrap();
    assert_eq!(credential.expires_at_ms(), Some(1_767_229_200_000));
    assert!(credential.plan_enabled());
}

/// The browser's part: requests the callback with the given query.
async fn browser(redirect: &str, query: &[(&str, &str)]) -> (u16, String) {
    let mut url = reqwest::Url::parse(redirect).unwrap();
    url.query_pairs_mut().extend_pairs(query);
    let response = reqwest::get(url).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    (response.status().as_u16(), response.text().await.unwrap())
}

fn query_of(url: &str) -> HashMap<String, String> {
    reqwest::Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

#[tokio::test]
async fn browser_sign_in_with_pkce() {
    let signer = Signer::new();
    let signing = signer.clone();
    // The nonce and challenge are only known once the session exists.
    let expected: Arc<Mutex<HashMap<String, String>>> = Arc::default();
    let known = expected.clone();
    let server = issuer(
        signer,
        Box::new(move |origin, form| {
            let known = known.lock().unwrap();
            assert_eq!(form["grant_type"], "authorization_code");
            assert_eq!(form["code"], "the-code");
            assert_eq!(form["client_id"], "issued-client");
            assert_eq!(form["redirect_uri"], known["redirect_uri"]);
            let challenge =
                URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(form["code_verifier"].as_bytes()));
            assert_eq!(challenge, known["code_challenge"]);
            let mut claims = claims(origin, "subject-1", "issued-client");
            claims["nonce"] = json!(known["nonce"]);
            (200, token_set(Some(signing.sign(&claims))))
        }),
    )
    .await;
    let store = Arc::new(MemoryCredentialStore::default());
    let auth = auth_for(&server, &store);
    let session = auth.start_login(LoginOptions::default()).await.unwrap();
    let url = session.authorize_url().to_owned();
    assert!(
        url.starts_with(&format!("{}/api/accounts/authorize?", server.origin)),
        "{url}"
    );
    let query = query_of(&url);
    assert_eq!(query["client_id"], "dynamic_agent_client");
    assert_eq!(query["agent_name_hint"], "Agent Planet");
    assert_eq!(query["response_type"], "code");
    assert_eq!(
        query["scope"],
        "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
    );
    assert_eq!(query["resource"], "https://api.openai.com/v1");
    assert_eq!(query["code_challenge_method"], "S256");
    assert!(query["ext_agent_host_id"].starts_with("urn:uuid:"));
    assert!(
        query["redirect_uri"].starts_with("http://127.0.0.1:")
            && query["redirect_uri"].ends_with("/auth/callback")
    );
    expected.lock().unwrap().clone_from(&query);
    let redirect = query["redirect_uri"].clone();
    let state = query["state"].clone();

    let finishing = tokio::spawn(session.finish(CancellationToken::new()));
    // Neither a wrong state nor another path consumes the attempt.
    let wrong = browser(
        &redirect,
        &[("state", "guess"), ("code", "x"), ("client_id", "y")],
    )
    .await;
    assert_eq!(wrong, (400, "Sign-in could not be verified".into()));
    assert_eq!(
        browser(&redirect.replace("callback", "other"), &[("state", &state)])
            .await
            .0,
        404
    );
    let (status, body) = browser(
        &redirect,
        &[
            ("state", &state),
            ("code", "the-code"),
            ("client_id", "issued-client"),
        ],
    )
    .await;
    assert_eq!(status, 200, "{body}");

    let credential = finishing.await.unwrap().unwrap();
    assert_eq!(credential.client_id, "issued-client");
    assert_eq!(credential.subject, "subject-1");
    assert_eq!(credential.access_token.as_deref(), Some("access-new"));
    assert!(credential.plan_enabled());
    assert!(store.credential().unwrap() == credential);
    let registration = store.load_registration().await.unwrap();
    assert_eq!(registration.client_id.as_deref(), Some("issued-client"));
    assert_eq!(
        registration.ext_agent_host_id.as_deref(),
        Some(query["ext_agent_host_id"].as_str())
    );
    // The listener is gone.
    assert!(reqwest::get(&redirect).await.is_err());

    // A later sign-in reuses the client and host, and hints the account.
    let again = auth.start_login(LoginOptions::default()).await.unwrap();
    let second = query_of(again.authorize_url());
    assert_eq!(second["client_id"], "issued-client");
    assert_eq!(second["ext_agent_host_id"], query["ext_agent_host_id"]);
    assert_eq!(second["id_token_hint"], credential.id_token.unwrap());
    assert!(!second.contains_key("agent_name_hint"));
    assert_ne!(second["state"], state);
}

#[tokio::test]
async fn a_denied_cancelled_or_late_sign_in_keeps_the_old_credential() {
    let server = issuer(
        Signer::new(),
        Box::new(|_, _| panic!("no token request expected")),
    )
    .await;
    let before = credential("access", 1);
    let store = Arc::new(MemoryCredentialStore::new(Some(before.clone())));
    let auth = auth_for(&server, &store);

    let session = auth.start_login(LoginOptions::default()).await.unwrap();
    let query = query_of(session.authorize_url());
    let finishing = tokio::spawn(session.finish(CancellationToken::new()));
    let denied = browser(
        &query["redirect_uri"],
        &[("state", &query["state"]), ("error", "access_denied")],
    )
    .await;
    assert_eq!(denied, (400, "Authorization was not completed".into()));
    assert!(
        finishing
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("authorization denied")
    );

    // A callback naming another client than the one signing in.
    let session = auth.start_login(LoginOptions::default()).await.unwrap();
    let query = query_of(session.authorize_url());
    let finishing = tokio::spawn(session.finish(CancellationToken::new()));
    let other = browser(
        &query["redirect_uri"],
        &[
            ("state", &query["state"]),
            ("code", "c"),
            ("client_id", "other"),
        ],
    )
    .await;
    assert_eq!(other.0, 400);
    assert!(finishing.await.unwrap().is_err());

    let session = auth.start_login(LoginOptions::default()).await.unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        session.finish(cancel).await,
        Err(AuthError::Cancelled)
    ));

    let session = auth
        .start_login(LoginOptions {
            timeout: Duration::from_millis(100),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        session
            .finish(CancellationToken::new())
            .await
            .unwrap_err()
            .to_string()
            .contains("timed out")
    );
    assert!(store.credential().unwrap() == before);
}

#[tokio::test]
async fn sign_out_revokes_and_keeps_the_identity() {
    let server = issuer(Signer::new(), Box::new(|_, _| (500, json!({})))).await;
    let store = Arc::new(MemoryCredentialStore::new(Some(credential("access", 1))));
    auth_for(&server, &store).logout().await.unwrap();
    let revoke = server
        .seen()
        .into_iter()
        .find(|s| s.line == "POST /revoke")
        .unwrap();
    let fields = form(&revoke.body);
    assert_eq!(fields["token"], "test-refresh");
    assert_eq!(fields["token_type_hint"], "refresh_token");
    assert_eq!(fields["client_id"], "client-1");
    let saved = store.credential().unwrap();
    assert!(
        saved.access_token.is_none() && saved.refresh_token.is_none() && saved.id_token.is_none()
    );
    assert_eq!(
        (saved.client_id.as_str(), saved.subject.as_str()),
        ("client-1", "subject-1")
    );
}

#[tokio::test]
async fn sign_out_refuses_a_revocation_endpoint_elsewhere() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        reply_json(
            stream,
            json!({ "revocation_endpoint": "http://127.0.0.1:1/revoke" }),
        )
        .await;
    })
    .await;
    let before = credential("access", 1);
    let store = Arc::new(MemoryCredentialStore::new(Some(before.clone())));
    assert!(auth_for(&server, &store).logout().await.is_err());
    assert!(store.credential().unwrap() == before);
}

#[tokio::test]
async fn lists_the_account_models() {
    let server = issuer(Signer::new(), Box::new(|_, _| (500, json!({})))).await;
    let (provider, _) = codex(&server, Transport::Http);
    let models = provider.list_models().await.unwrap();
    assert_eq!(models.len(), 2);
    let first = &models[0];
    assert_eq!(
        (first.id.as_str(), first.name.as_str(), first.listed),
        ("gpt-a", "GPT-A", true)
    );
    assert_eq!(
        (
            first.context_window,
            first.max_context_window,
            first.max_output
        ),
        (400_000, 500_000, 32_768)
    );
    assert!(!first.supports_images);
    assert_eq!(first.reasoning_efforts, ["low", "high"]);
    let hidden = &models[1];
    assert_eq!(
        (hidden.listed, hidden.context_window, hidden.supports_images),
        (false, 272_000, true)
    );
    assert_eq!(hidden.reasoning_efforts, ["low", "medium", "high", "xhigh"]);
    let reference = first.model_ref(Some("low".into()));
    assert_eq!(reference.provider, "openai-codex");
    let request = server
        .seen()
        .into_iter()
        .find(|s| s.line == "GET /v1/models")
        .unwrap();
    assert_eq!(request.headers["authorization"], "Bearer access-1");
}
