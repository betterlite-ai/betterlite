use std::time::Duration;

use async_trait::async_trait;
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use http::header::AUTHORIZATION;
use reqwest::Response;
use secrecy::{ExposeSecret as _, SecretString};
use uuid::Uuid;

use crate::gigachat_tokens::cache::{EXPIRY_BUFFER_MILLIS, TokenCache};
use crate::gigachat_tokens::error::GigachatAuthError;
use crate::gigachat_tokens::reply::{MAX_REPLY_BYTES, TokenReply, decode_token_reply};
use crate::gigachat_tokens::request::GigachatTokenRequest;
use crate::gigachat_tokens::runtime::GigachatRuntime;
use crate::gigachat_tokens::tokens::GigachatTokens;

pub const ACCESS_TOKEN_VARIABLE: &str = "GIGACHAT_ACCESS_TOKEN";
pub const CREDENTIALS_VARIABLE: &str = "GIGACHAT_CREDENTIALS";
pub const API_KEY_VARIABLE: &str = "GIGACHAT_API_KEY";
pub const SCOPE_VARIABLE: &str = "GIGACHAT_SCOPE";
pub const AUTH_URL_VARIABLE: &str = "GIGACHAT_AUTH_URL";
const DEFAULT_AUTH_URL: &str = "https://ngw.devices.sberbank.ru:9443/api/v2/oauth";
const DEFAULT_SCOPE: &str = "GIGACHAT_API_PERS";

const OAUTH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REJECTED_BYTES: usize = 1024;

pub struct GigachatAuthenticator<R: GigachatRuntime> {
    secrets: LiveSecrets,
    client: reqwest::Client,
    runtime: R,
    cache: TokenCache,
}

impl<R: GigachatRuntime> GigachatAuthenticator<R> {
    pub fn new(secrets: LiveSecrets, client: reqwest::Client, runtime: R) -> Self {
        Self {
            secrets,
            client,
            runtime,
            cache: TokenCache::default(),
        }
    }

    // get_secret_str on every call, so a manager-held or rotated value reaches the next token request
    async fn read(&self, variable: &str) -> Result<Option<SecretString>, GigachatAuthError> {
        self.secrets
            .secret_str(variable)
            .await
            .map_err(|source| GigachatAuthError::Secret { source })
    }

    // _get_credentials: the request's, then GIGACHAT_CREDENTIALS, then GIGACHAT_API_KEY, each read only when the one before is unset
    async fn credentials(
        &self,
        request: &GigachatTokenRequest,
    ) -> Result<SecretString, GigachatAuthError> {
        if let Some(passed) = request
            .credentials
            .as_ref()
            .filter(|credentials| !credentials.expose_secret().is_empty())
        {
            return Ok(passed.clone());
        }
        if let Some(read) = self.read(CREDENTIALS_VARIABLE).await? {
            return Ok(read);
        }
        self.read(API_KEY_VARIABLE)
            .await?
            .ok_or(GigachatAuthError::MissingCredentials)
    }

    // `passed or get_secret_str(variable) or default`, as _get_scope and _get_auth_url read it
    async fn setting(
        &self,
        passed: Option<&str>,
        variable: &str,
        default: &str,
    ) -> Result<String, GigachatAuthError> {
        if let Some(value) = passed.filter(|value| !value.is_empty()) {
            return Ok(value.to_owned());
        }
        Ok(self.read(variable).await?.map_or_else(
            || default.to_owned(),
            |value| value.expose_secret().to_owned(),
        ))
    }

    async fn request_token(
        &self,
        credentials: &SecretString,
        scope: &str,
        auth_url: &str,
    ) -> Result<TokenReply, GigachatAuthError> {
        tracing::debug!("Requesting GigaChat access token from {auth_url}");
        let request = oauth_request(
            &self.client,
            auth_url,
            credentials,
            self.runtime.request_uid(),
            scope,
        )?;
        let response = self
            .client
            .execute(request)
            .await
            .map_err(|source| GigachatAuthError::Transport { source })?;
        let status = response.status();
        if !status.is_success() {
            let body = read_prefix(response, MAX_REJECTED_BYTES)
                .await
                .map_err(|source| GigachatAuthError::Transport { source })?;
            return Err(GigachatAuthError::Rejected {
                status,
                body: decode_replacing_invalid(&body),
            });
        }
        let body = read_prefix(response, MAX_REPLY_BYTES.saturating_add(1))
            .await
            .map_err(|source| GigachatAuthError::Transport { source })?;
        if body.len() > MAX_REPLY_BYTES {
            return Err(GigachatAuthError::InvalidReply);
        }
        let reply = decode_token_reply(&body)?;
        tracing::debug!("GigaChat access token obtained successfully");
        Ok(reply)
    }

    async fn remember(&self, cache_key: &str, reply: &TokenReply) {
        let Some(expires_at) = reply.expires_at else {
            return;
        };
        if expires_at == 0 {
            return;
        }
        let now_millis = self.runtime.now_millis();
        if now_millis < expires_at.saturating_sub(EXPIRY_BUFFER_MILLIS) {
            self.cache
                .insert(
                    cache_key.to_owned(),
                    reply.token.clone(),
                    expires_at,
                    now_millis,
                )
                .await;
        }
    }
}

#[async_trait]
impl<R: GigachatRuntime> GigachatTokens for GigachatAuthenticator<R> {
    async fn access_token(
        &self,
        request: &GigachatTokenRequest,
    ) -> Result<SecretString, GigachatAuthError> {
        if let Some(token) = request
            .access_token
            .as_ref()
            .filter(|token| !token.expose_secret().is_empty())
        {
            return Ok(token.clone());
        }
        if let Some(token) = self.read(ACCESS_TOKEN_VARIABLE).await? {
            return Ok(token);
        }
        let credentials = self.credentials(request).await?;
        // LiteLLM reads the scope and the auth URL before the cache, so a cache hit still asks for both
        let scope = self
            .setting(request.scope.as_deref(), SCOPE_VARIABLE, DEFAULT_SCOPE)
            .await?;
        let auth_url = self
            .setting(
                request.auth_url.as_deref(),
                AUTH_URL_VARIABLE,
                DEFAULT_AUTH_URL,
            )
            .await?;
        let prefix: String = credentials.expose_secret().chars().take(16).collect();
        let cache_key = format!("gigachat_token:{prefix}");
        let now_millis = self.runtime.now_millis();
        if let Some(token) = self.cache.lookup(&cache_key, now_millis).await {
            tracing::debug!("Using cached GigaChat access token");
            return Ok(token);
        }
        let reply = self.request_token(&credentials, &scope, &auth_url).await?;
        self.remember(&cache_key, &reply).await;
        Ok(reply.token)
    }
}

pub(super) fn oauth_request(
    client: &reqwest::Client,
    auth_url: &str,
    credentials: &SecretString,
    request_uid: Uuid,
    scope: &str,
) -> Result<reqwest::Request, GigachatAuthError> {
    let mut request = client
        .post(auth_url)
        .header(
            AUTHORIZATION,
            format!("Basic {}", credentials.expose_secret()),
        )
        .header("RqUID", request_uid.to_string())
        .form(&[("scope", scope)])
        .timeout(OAUTH_TIMEOUT)
        .build()
        .map_err(|source| GigachatAuthError::Transport { source })?;
    // A basic credential never reaches Debug output or a log line
    if let Some(value) = request.headers_mut().get_mut(AUTHORIZATION) {
        value.set_sensitive(true);
    }
    Ok(request)
}

async fn read_prefix(mut response: Response, limit: usize) -> Result<Vec<u8>, reqwest::Error> {
    let mut body = Vec::new();
    loop {
        let remaining = limit.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        let Some(chunk) = response.chunk().await? else {
            break;
        };
        let keep = remaining.min(chunk.len());
        body.extend_from_slice(chunk.get(..keep).unwrap_or_default());
    }
    Ok(body)
}
