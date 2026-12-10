use std::sync::Arc;

use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use serde_json::Value;

use super::{
    AuthError, ChatGptCredential, CredentialStore, SIWC_DYNAMIC_CLIENT_ID, SIWC_ISSUER,
    TOKEN_TIMEOUT,
};
use crate::url_policy::{OFFICIAL_RESOURCE, is_loopback_http};

/// A token is refreshed this long before it expires.
const REFRESH_MARGIN_MS: i64 = 60_000;
const UNREADABLE_KEYS: &str = "unreadable signing keys";
const IDENTITY_CHANGED: &str = "account identity changed; previous connection preserved";
/// These mean the stored refresh token can never work again.
const DEAD_REFRESH_CODES: [&str; 6] = [
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

/// Where the sign-in traffic goes. Credentials are only ever sent to the
/// official addresses; a loopback address is accepted for tests.
#[derive(Clone, Debug)]
pub struct AuthEndpoints {
    issuer: String,
    resource: String,
}

impl Default for AuthEndpoints {
    fn default() -> Self {
        AuthEndpoints {
            issuer: SIWC_ISSUER.into(),
            resource: OFFICIAL_RESOURCE.into(),
        }
    }
}

impl AuthEndpoints {
    /// A fake issuer on this machine.
    pub fn loopback(issuer: impl Into<String>) -> anyhow::Result<Self> {
        let issuer = issuer.into();
        anyhow::ensure!(
            is_loopback_http(&issuer),
            "only a 127.0.0.1 issuer can replace the official one"
        );
        Ok(AuthEndpoints {
            issuer,
            ..Default::default()
        })
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }
    pub(super) fn resource(&self) -> &str {
        &self.resource
    }
    pub(super) fn authorize_url(&self) -> String {
        format!("{}/api/accounts/authorize", self.issuer)
    }
    fn token_url(&self) -> String {
        format!("{}/api/accounts/oauth/token", self.issuer)
    }
    fn jwks_url(&self) -> String {
        format!("{}/.well-known/jwks.json", self.issuer)
    }
    fn discovery_url(&self) -> String {
        format!("{}/.well-known/openid-configuration", self.issuer)
    }
}

#[derive(Deserialize)]
pub(super) struct Tokens {
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub token_type: Option<String>,
    pub expires_in: Option<f64>,
    pub scope: Option<String>,
    pub earliest_refresh_at: Option<Value>,
}

/// Who an ID token speaks for.
pub(super) struct Identity {
    pub subject: String,
    pub issuer: String,
    pub email: Option<String>,
}

pub(super) struct Inner {
    pub store: Arc<dyn CredentialStore>,
    pub endpoints: AuthEndpoints,
    pub http: reqwest::Client,
    refresh: tokio::sync::Mutex<()>,
    keys: tokio::sync::Mutex<Option<JwkSet>>,
}

/// The ChatGPT sign-in: hands out a usable access token, refreshing and saving
/// it when needed. Share one instance per store.
#[derive(Clone)]
pub struct ChatGptAuth {
    pub(super) inner: Arc<Inner>,
}

pub(crate) fn http_client() -> anyhow::Result<reqwest::Client> {
    // A redirect would carry the credential somewhere else.
    Ok(reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

fn network(error: reqwest::Error) -> AuthError {
    // The URL of a sign-in request can be long and is not useful here.
    AuthError::Network(error.without_url().to_string())
}

pub(super) fn store_error(error: anyhow::Error) -> AuthError {
    AuthError::Store(error.to_string())
}

impl ChatGptAuth {
    pub fn new(store: Arc<dyn CredentialStore>) -> anyhow::Result<Self> {
        Self::with_endpoints(store, AuthEndpoints::default())
    }

    pub fn with_endpoints(
        store: Arc<dyn CredentialStore>,
        endpoints: AuthEndpoints,
    ) -> anyhow::Result<Self> {
        Ok(ChatGptAuth {
            inner: Arc::new(Inner {
                store,
                endpoints,
                http: http_client()?,
                refresh: Default::default(),
                keys: Default::default(),
            }),
        })
    }

    pub fn store(&self) -> &Arc<dyn CredentialStore> {
        &self.inner.store
    }

    /// The sign-in with an access token that is good for at least a minute and
    /// may spend the ChatGPT plan.
    pub async fn credential(&self) -> Result<ChatGptCredential, AuthError> {
        let current = self.inner.store.load().await.map_err(store_error)?;
        let mut current = match current {
            Some(c)
                if c.access_token.is_some()
                    && !c.client_id.is_empty()
                    && c.client_id != SIWC_DYNAMIC_CLIENT_ID =>
            {
                c
            }
            _ => return Err(AuthError::SignInRequired),
        };
        if !usable(&current) {
            // The issuer rotates the refresh token: once the request is on its
            // way the result must be saved even if the caller is cancelled, or
            // the stored token is already spent. So it runs on its own task.
            let auth = self.clone();
            current = tokio::spawn(async move { auth.refresh_locked().await })
                .await
                .map_err(|error| {
                    AuthError::Network(format!("token refresh task failed: {error}"))
                })??;
        }
        if !current.plan_enabled() {
            return Err(AuthError::PlanNotEnabled);
        }
        Ok(current)
    }

    async fn refresh_locked(&self) -> Result<ChatGptCredential, AuthError> {
        let _serial = self.inner.refresh.lock().await;
        let _store = self.inner.store.lock().await.map_err(store_error)?;
        // Someone else may have refreshed while this waited.
        let latest = self
            .inner
            .store
            .load()
            .await
            .map_err(store_error)?
            .ok_or(AuthError::SignInRequired)?;
        let Some(refresh_token) = latest.refresh_token.clone() else {
            return Err(AuthError::SignInRequired);
        };
        if usable(&latest) {
            return Ok(latest);
        }
        let tokens = self
            .token_request(&[
                ("grant_type", "refresh_token"),
                ("client_id", &latest.client_id),
                ("refresh_token", &refresh_token),
            ])
            .await;
        let mut tokens = match tokens {
            Ok(tokens) => tokens,
            Err(error) => {
                if matches!(&error, AuthError::Token { code, .. } if DEAD_REFRESH_CODES.contains(&code.as_str()))
                {
                    self.inner
                        .store
                        .save(&latest.without_tokens())
                        .await
                        .map_err(store_error)?;
                }
                return Err(error);
            }
        };
        let kept = || Identity {
            subject: latest.subject.clone(),
            issuer: latest.issuer.clone(),
            email: latest.email.clone(),
        };
        let verified = match &tokens.id_token {
            Some(id_token) => Some(
                self.verify_id_token(id_token, &latest.client_id, None, Some(&latest))
                    .await,
            ),
            None => None,
        };
        let identity = match verified {
            None => kept(),
            Some(Ok(identity)) => identity,
            // The refresh went through and the issuer has replaced the refresh token: only
            // the keys to check the new ID token could not be fetched now. Dropping the new
            // tokens would leave a used refresh token and a sign-in to do again, so they are
            // kept for the identity already known, without the unchecked ID token.
            Some(Err(error @ (AuthError::Network(_) | AuthError::Invalid(UNREADABLE_KEYS)))) => {
                tracing::warn!("ChatGPT refresh kept without checking its ID token: {error}");
                tokens.id_token = None;
                kept()
            }
            // Another account's tokens are never saved as this one. The saved refresh token
            // was used up by the refresh, so this sign-in will not work again.
            Some(Err(AuthError::Invalid(IDENTITY_CHANGED))) => {
                return Err(AuthError::Invalid(
                    "the refresh returned another account; sign in again",
                ));
            }
            Some(Err(error)) => return Err(error),
        };
        let host = latest.ext_agent_host_id.clone();
        let updated = credential_from(
            tokens,
            latest.client_id.clone(),
            host,
            identity,
            Some(&latest),
        )?;
        self.inner.store.save(&updated).await.map_err(store_error)?;
        Ok(updated)
    }

    pub(super) async fn token_request(&self, fields: &[(&str, &str)]) -> Result<Tokens, AuthError> {
        let mut form = reqwest::Url::parse("http://form.invalid/").expect("static url");
        form.query_pairs_mut()
            .extend_pairs(fields)
            .append_pair("resource", self.inner.endpoints.resource());
        let response = self
            .inner
            .http
            .post(self.inner.endpoints.token_url())
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "application/json")
            .body(form.query().unwrap_or_default().to_owned())
            .timeout(TOKEN_TIMEOUT)
            .send()
            .await
            .map_err(network)?;
        let status = response.status();
        let text = response.text().await.map_err(network)?;
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() {
            // Only the code is kept: even an OAuth error body may hold secrets.
            let error = &body["error"];
            let code = error
                .as_str()
                .or_else(|| error["code"].as_str())
                .unwrap_or("token_request_failed");
            return Err(AuthError::Token {
                status: status.as_u16(),
                code: code.to_owned(),
            });
        }
        let tokens: Tokens = serde_json::from_value(body)
            .map_err(|_| AuthError::Invalid("ChatGPT returned an invalid token set"))?;
        let complete = tokens
            .access_token
            .as_deref()
            .is_some_and(|t| !t.is_empty())
            && tokens
                .refresh_token
                .as_deref()
                .is_some_and(|t| !t.is_empty())
            && tokens.expires_in.is_some_and(|s| s.is_finite() && s > 0.0)
            && tokens
                .token_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("bearer"));
        if !complete {
            return Err(AuthError::Invalid("ChatGPT returned an invalid token set"));
        }
        Ok(tokens)
    }

    async fn fetch_keys(&self) -> Result<JwkSet, AuthError> {
        let response = self
            .inner
            .http
            .get(self.inner.endpoints.jwks_url())
            .timeout(TOKEN_TIMEOUT)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(network)?;
        let text = response.text().await.map_err(network)?;
        serde_json::from_str(&text).map_err(|_| AuthError::Invalid(UNREADABLE_KEYS))
    }

    async fn decoding_key(&self, key_id: Option<&str>) -> Result<DecodingKey, AuthError> {
        let find = |set: &JwkSet| match key_id {
            Some(id) => set.find(id).cloned(),
            None if set.keys.len() == 1 => set.keys.first().cloned(),
            None => None,
        };
        let mut cached = self.inner.keys.lock().await;
        let mut key = cached.as_ref().and_then(find);
        if key.is_none() {
            // Unknown key id: the issuer rotated its keys since the last fetch.
            let set = self.fetch_keys().await?;
            key = find(&set);
            *cached = Some(set);
        }
        let key = key.ok_or(AuthError::Invalid("ID token signing key not found"))?;
        DecodingKey::from_jwk(&key).map_err(|_| AuthError::Invalid("unusable ID token signing key"))
    }

    pub(super) async fn verify_id_token(
        &self,
        id_token: &str,
        client_id: &str,
        nonce: Option<&str>,
        previous: Option<&ChatGptCredential>,
    ) -> Result<Identity, AuthError> {
        let header = jsonwebtoken::decode_header(id_token)
            .map_err(|_| AuthError::Invalid("malformed ID token"))?;
        if !matches!(header.alg, Algorithm::RS256 | Algorithm::ES256) {
            return Err(AuthError::Invalid("ID token algorithm not allowed"));
        }
        let key = self.decoding_key(header.kid.as_deref()).await?;
        let mut validation = Validation::new(header.alg);
        validation.leeway = 5;
        validation.validate_nbf = true;
        validation.set_issuer(&[self.inner.endpoints.issuer()]);
        validation.set_audience(&[client_id]);
        validation.set_required_spec_claims(&["sub", "exp", "iss", "aud"]);
        let claims = jsonwebtoken::decode::<Value>(id_token, &key, &validation)
            .map_err(|_| AuthError::Invalid("ID token verification failed"))?
            .claims;
        if !claims["iat"].is_number() {
            return Err(AuthError::Invalid("ID token missing issue time"));
        }
        if nonce.is_some_and(|nonce| claims["nonce"].as_str() != Some(nonce)) {
            return Err(AuthError::Invalid("ID token nonce mismatch"));
        }
        let subject = claims["sub"].as_str().filter(|s| !s.is_empty());
        let subject = subject
            .ok_or(AuthError::Invalid("ID token missing subject"))?
            .to_owned();
        let authorized = claims.get("azp");
        let many_audiences = claims["aud"].as_array().is_some_and(|a| a.len() > 1);
        if (many_audiences && authorized.and_then(Value::as_str) != Some(client_id))
            || authorized.is_some_and(|azp| azp.as_str() != Some(client_id))
        {
            return Err(AuthError::Invalid("ID token authorized-party mismatch"));
        }
        let issuer = claims["iss"].as_str().unwrap_or_default().to_owned();
        if let Some(previous) = previous.filter(|p| !p.subject.is_empty())
            && (previous.subject != subject
                || previous.issuer != issuer
                || previous.client_id != client_id)
        {
            return Err(AuthError::Invalid(IDENTITY_CHANGED));
        }
        Ok(Identity {
            subject,
            issuer,
            email: claims["email"].as_str().map(str::to_owned),
        })
    }

    /// Revokes the refresh token and clears the tokens, keeping the identity
    /// for a later sign-in. Fails (and keeps the tokens) when the revocation
    /// does not go through, so that it can be retried.
    pub async fn logout(&self) -> Result<(), AuthError> {
        let _serial = self.inner.refresh.lock().await;
        let _store = self.inner.store.lock().await.map_err(store_error)?;
        let Some(old) = self.inner.store.load().await.map_err(store_error)? else {
            return Ok(());
        };
        if let Some(refresh_token) = &old.refresh_token {
            let discovery = self
                .inner
                .http
                .get(self.inner.endpoints.discovery_url())
                .timeout(std::time::Duration::from_secs(10))
                .send()
                .await
                .map_err(network)?
                .text()
                .await
                .map_err(network)?;
            let config: Value = serde_json::from_str(&discovery).unwrap_or(Value::Null);
            let endpoint = config["revocation_endpoint"]
                .as_str()
                .and_then(|url| reqwest::Url::parse(url).ok())
                .ok_or(AuthError::Invalid("no revocation endpoint"))?;
            let issuer = reqwest::Url::parse(self.inner.endpoints.issuer())
                .map_err(|_| AuthError::Invalid("invalid issuer"))?;
            if endpoint.origin() != issuer.origin() {
                return Err(AuthError::Invalid("unexpected revocation endpoint"));
            }
            let mut form = reqwest::Url::parse("http://form.invalid/").expect("static url");
            form.query_pairs_mut()
                .append_pair("token", refresh_token)
                .append_pair("token_type_hint", "refresh_token")
                .append_pair("client_id", &old.client_id);
            let response = self
                .inner
                .http
                .post(endpoint)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(form.query().unwrap_or_default().to_owned())
                .timeout(std::time::Duration::from_secs(10))
                .send()
                .await
                .map_err(network)?;
            if !response.status().is_success() {
                return Err(AuthError::Token {
                    status: response.status().as_u16(),
                    code: "revocation_failed; retry disconnect".into(),
                });
            }
        }
        self.inner
            .store
            .save(&old.without_tokens())
            .await
            .map_err(store_error)
    }
}

fn usable(credential: &ChatGptCredential) -> bool {
    credential.access_token.is_some()
        && credential
            .expires_at_ms()
            .is_some_and(|at| at > ad_core::now_ms() + REFRESH_MARGIN_MS)
}

fn timestamp(ms: i64) -> Option<String> {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

pub(super) fn credential_from(
    tokens: Tokens,
    client_id: String,
    host_id: Option<String>,
    identity: Identity,
    previous: Option<&ChatGptCredential>,
) -> Result<ChatGptCredential, AuthError> {
    let scopes = match &tokens.scope {
        Some(scope) => scope.split_whitespace().map(str::to_owned).collect(),
        None => previous.map(|p| p.scopes.clone()).unwrap_or_default(),
    };
    let now = ad_core::now_ms();
    let lifetime_ms = (tokens.expires_in.unwrap_or_default() * 1000.0) as i64;
    let expires_at = timestamp(now.saturating_add(lifetime_ms)).ok_or(AuthError::Invalid(
        "ChatGPT returned an invalid token lifetime",
    ))?;
    Ok(ChatGptCredential {
        issuer: identity.issuer,
        subject: identity.subject,
        email: identity
            .email
            .or_else(|| previous.and_then(|p| p.email.clone())),
        client_id,
        ext_agent_host_id: host_id,
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
        id_token: tokens
            .id_token
            .or_else(|| previous.and_then(|p| p.id_token.clone())),
        token_type: tokens.token_type,
        expires_in: tokens.expires_in,
        saved_at: timestamp(now),
        expires_at: Some(expires_at),
        earliest_refresh_at: tokens.earliest_refresh_at,
        scopes,
    })
}
