use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE;
use betterlite_auth::oauth_client::OAuthClient;
use betterlite_auth::oauth_client::authorization::{AuthorizationRequest, authorization_url};
use betterlite_auth::oauth_client::discovery::{DiscoverySource, fetch_discovery};
use betterlite_auth::oauth_client::google::{GOOGLE_DISCOVERY_URL, GOOGLE_SCOPES};
use betterlite_auth::oauth_client::microsoft::microsoft_sso_client;
use betterlite_auth::sso_mappings::settings::{MissingVariable, generic_sso_settings};
use betterlite_config::sso_identity_bridge::SsoIdentityBridgeSettings;
use indexmap::IndexMap;
use secrecy::SecretString;
use url::Url;

use crate::google_sso::GoogleSsoError;
use crate::middleware::request_root_paths::{get_request_root_path, request_base_url};
use crate::saml_entrypoints::error::internal_error;
use crate::sso_pkce::{
    GenericSsoRedirect, PKCE_VERIFIER_CACHE_PREFIX, PkceChallengeParams, VerifierEntropy,
    generic_sso_redirect_params,
};
use crate::sso_return_targets::callback::get_redirect_url_for_sso;
use crate::sso_return_targets::cookie::is_secure_request;

use super::SSO_CALLBACK_ROUTE;
use super::cookie::{
    OAUTH_STATE_COOKIE, OAUTH_STATE_MAX_AGE_SECONDS, SSO_STATE_COOKIE, state_cookie, with_return_to,
};
use super::response;
use super::state::SsoLoginEntryState;

// generate_random_state(64) draws 48 bytes and urlsafe base64 encodes them
const STATE_RANDOM_BYTES: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginProvider {
    Google,
    Microsoft,
    Generic,
}

// should_use_sso_handler: presence selects the provider, so an empty client id still wins over the next one
#[must_use]
pub fn select_provider(providers: &SsoIdentityBridgeSettings) -> Option<LoginProvider> {
    if providers.google_client_id.is_some() {
        return Some(LoginProvider::Google);
    }
    if providers.microsoft_client_id.is_some() {
        return Some(LoginProvider::Microsoft);
    }
    if providers.generic_client_id.is_some() {
        return Some(LoginProvider::Generic);
    }
    None
}

pub async fn login(
    state: &SsoLoginEntryState,
    request: &Request,
    provider: LoginProvider,
    return_to: Option<&str>,
) -> Response {
    let redirect_url = callback_url(state, request);
    let outcome = match provider {
        LoginProvider::Google => google(state, &redirect_url).await,
        LoginProvider::Microsoft => microsoft(state, &redirect_url),
        LoginProvider::Generic => generic(state, request, &redirect_url).await,
    };
    match outcome {
        Ok(redirect) => with_return_to(redirect, state, request, return_to),
        Err(error) => error,
    }
}

// get_redirect_url_for_sso for always the regular callback; existing_key travels in the state, never in the URL
fn callback_url(state: &SsoLoginEntryState, request: &Request) -> String {
    let root_path = get_request_root_path(request.extensions(), "");
    let base = request_base_url(request, &root_path);
    let proxy_base_url = state.custom_urls.proxy_base_url.as_deref();
    get_redirect_url_for_sso(proxy_base_url, &base, &root_path, SSO_CALLBACK_ROUTE, None)
}

// SSOProvider's OAuthClient: the secret the section holds and the callback this route computed
fn oauth_client(
    client_id: Option<&str>,
    client_secret: SecretString,
    redirect_url: &str,
    scopes: Vec<String>,
    allow_insecure_http: bool,
) -> OAuthClient {
    OAuthClient {
        client_id: client_id.map(str::to_owned).unwrap_or_default(),
        client_secret,
        redirect_uri: Some(redirect_url.to_owned()),
        scopes,
        allow_insecure_http,
        additional_headers: HeaderMap::new(),
    }
}

async fn google(state: &SsoLoginEntryState, redirect_url: &str) -> Result<Response, Response> {
    let Some(client_secret) = state.settings.google.client_secret.clone() else {
        let error = GoogleSsoError::MissingClientSecret;
        return Err(response::oauth_shape(error.response(), &error.to_string()));
    };
    let client = oauth_client(
        state.settings.providers.google_client_id.as_deref(),
        client_secret,
        redirect_url,
        GOOGLE_SCOPES.iter().copied().map(str::to_owned).collect(),
        state.google.allow_insecure_http,
    );
    let discovery_url = state
        .google
        .discovery_url
        .clone()
        .unwrap_or_else(|| GOOGLE_DISCOVERY_URL.to_owned());
    let discovery = fetch_discovery(
        &client,
        &state.transport,
        &DiscoverySource::WellKnown(discovery_url),
    )
    .await
    .map_err(|error| response::oauth_shape(error.response(), &error.to_string()))?;
    authorization_redirect(&client, &discovery.authorization_endpoint, &state.entropy)
}

// CustomMicrosoftSSO with the tenant microsoft_sso_client resolves to common when MICROSOFT_TENANT is absent
fn microsoft(state: &SsoLoginEntryState, redirect_url: &str) -> Result<Response, Response> {
    let client_id = state
        .settings
        .providers
        .microsoft_client_id
        .clone()
        .unwrap_or_default();
    let client = microsoft_sso_client(&state.settings.microsoft, &client_id, redirect_url)
        .map_err(|error| response::oauth_shape(error.response(), &error.to_string()))?;
    authorization_redirect(
        &client.oauth,
        &client.discovery.authorization_endpoint,
        &state.entropy,
    )
}

// fastapi_sso's get_login_redirect(state=None): a fresh state, its sso_state cookie, and the provider URL
fn authorization_redirect(
    client: &OAuthClient,
    endpoint: &str,
    entropy: &dyn VerifierEntropy,
) -> Result<Response, Response> {
    let state_value = random_state(entropy)?;
    let url = authorization_url_for(client, endpoint, &state_value)?;
    let cookie = state_cookie(
        SSO_STATE_COOKIE,
        &state_value,
        None,
        !client.allow_insecure_http,
    );
    Ok(response::redirect(url.as_str(), &[cookie]))
}

fn authorization_url_for(
    client: &OAuthClient,
    endpoint: &str,
    state_value: &str,
) -> Result<Url, Response> {
    authorization_url(
        client,
        &AuthorizationRequest {
            endpoint: endpoint.to_owned(),
            state: Some(state_value.to_owned()),
            redirect_uri: None,
            extra_params: Vec::new(),
        },
    )
    .map_err(|error| response::oauth_shape(error.response(), &error.to_string()))
}

async fn generic(
    state: &SsoLoginEntryState,
    request: &Request,
    redirect_url: &str,
) -> Result<Response, Response> {
    let settings = &state.settings;
    let generic = generic_sso_settings(&settings.mappings)
        .map_err(|MissingVariable(exception)| response::proxy_exception(&exception))?;
    let client = oauth_client(
        settings.providers.generic_client_id.as_deref(),
        generic.client_secret,
        redirect_url,
        generic.scope,
        // SSOProvider(..., allow_insecure_http=True), so its sso_state cookie is never Secure
        true,
    );
    let redirect = generic_sso_redirect_params(None, &settings.pkce, &state.entropy)
        .map_err(|_error| internal_error())?;
    let mut cookies = vec![state_cookie(
        SSO_STATE_COOKIE,
        &redirect.params.state,
        None,
        false,
    )];
    let mut location = authorization_url_for(
        &client,
        &generic.authorization_endpoint,
        &redirect.params.state,
    )?;
    if let Some(cookie) = bind_pkce(state, request, &redirect, &mut location).await? {
        cookies.push(cookie);
    }
    Ok(response::redirect(location.as_str(), &cookies))
}

// get_generic_sso_redirect_response's PKCE block: the verifier lands first, then the URL params, then the CSRF cookie
async fn bind_pkce(
    state: &SsoLoginEntryState,
    request: &Request,
    redirect: &GenericSsoRedirect,
    location: &mut Url,
) -> Result<Option<String>, Response> {
    let Some(verifier) = redirect.code_verifier.as_ref() else {
        return Ok(None);
    };
    store_verifier(state, &redirect.params.state, verifier).await?;
    if let Some(pkce) = redirect.params.pkce.as_ref() {
        *location = with_challenge(location, pkce);
    }
    let secure = is_secure_request(request, &state.trusted_network);
    Ok(Some(state_cookie(
        OAUTH_STATE_COOKIE,
        &redirect.params.state,
        Some(OAUTH_STATE_MAX_AGE_SECONDS),
        secure,
    )))
}

// the verifier lands in the cache before the redirect leaves, so a failed write answers instead of a broken login
async fn store_verifier(
    state: &SsoLoginEntryState,
    state_value: &str,
    verifier: &SecretString,
) -> Result<(), Response> {
    let key = format!("{PKCE_VERIFIER_CACHE_PREFIX}{state_value}");
    state
        .verifiers
        .store(&key, verifier)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the PKCE verifier could not be stored");
            internal_error()
        })
}

// parse_qs and urlencode(doseq=True): blanks drop, repeated values stay grouped, and an assigned key keeps its place
fn with_challenge(url: &Url, pkce: &PkceChallengeParams) -> Url {
    let mut groups = query_groups(url);
    let assigned = [
        ("code_challenge", pkce.code_challenge.clone()),
        (
            "code_challenge_method",
            pkce.code_challenge_method.to_owned(),
        ),
    ];
    for (name, value) in assigned {
        let group = groups.entry(name.to_owned()).or_default();
        *group = vec![value];
    }
    let mut pairs: Vec<(String, String)> = Vec::new();
    for (name, values) in groups {
        for value in values {
            pairs.push((name.clone(), value));
        }
    }
    let mut rewritten = url.clone();
    rewritten.query_pairs_mut().clear().extend_pairs(pairs);
    rewritten
}

// parse_qs keeps the first appearance order and drops a key whose values are all blank
fn query_groups(url: &Url) -> IndexMap<String, Vec<String>> {
    let mut groups: IndexMap<String, Vec<String>> = IndexMap::new();
    for (name, value) in url.query_pairs() {
        if value.is_empty() {
            continue;
        }
        groups
            .entry(name.into_owned())
            .or_default()
            .push(value.into_owned());
    }
    groups
}

// fastapi_sso's get_login_redirect(state=None) uses the state __enter__ generated from the OS entropy
fn random_state(entropy: &dyn VerifierEntropy) -> Result<String, Response> {
    let mut bytes = [0_u8; STATE_RANDOM_BYTES];
    entropy
        .fill(&mut bytes)
        .map_err(|_error| internal_error())?;
    Ok(URL_SAFE.encode(bytes))
}
