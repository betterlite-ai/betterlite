use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::oauth_client::OAuthClient;
use betterlite_auth::oauth_client::discovery::{DiscoverySource, fetch_discovery};
use betterlite_auth::oauth_client::google::{GOOGLE_DISCOVERY_URL, GOOGLE_SCOPES};
use betterlite_auth::oauth_client::microsoft::microsoft_sso_client;
use betterlite_auth::sso_mappings::settings::{MissingVariable, generic_sso_settings};
use betterlite_config::sso_identity_bridge::SsoIdentityBridgeSettings;
use secrecy::SecretString;
use url::Url;

use crate::google_sso::GoogleSsoError;
use crate::saml_entrypoints::error::internal_error;
use crate::sso_pkce::{
    GenericSsoRedirect, PKCE_VERIFIER_CACHE_PREFIX, generic_sso_redirect_params,
};
use crate::sso_return_targets::callback::get_redirect_url_for_sso;
use crate::sso_return_targets::cookie::is_secure_request;
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_base::request_host::RequestHost;

use super::SSO_CALLBACK_ROUTE;
use super::cookie::{
    OAUTH_STATE_COOKIE, OAUTH_STATE_MAX_AGE_SECONDS, SSO_STATE_COOKIE, state_cookie, with_return_to,
};
use super::query::with_challenge;
use super::response;
use super::state::SsoLoginEntryState;

mod authorization;
use self::authorization::{authorization_redirect, authorization_url_for};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginProvider {
    Google,
    Microsoft,
    Generic,
}

// should_use_sso_handler: presence selects the provider, so an empty client id still wins over the next one
#[must_use]
pub fn select_provider(providers: &SsoIdentityBridgeSettings) -> Option<LoginProvider> {
    select_oauth_provider(
        providers.google_client_id.as_deref(),
        providers.microsoft_client_id.as_deref(),
        providers.generic_client_id.as_deref(),
    )
}

// Unlike active_sso_provider, readiness and OAuth dispatch deliberately ignore SAML.
#[must_use]
pub const fn select_oauth_provider(
    google_client_id: Option<&str>,
    microsoft_client_id: Option<&str>,
    generic_client_id: Option<&str>,
) -> Option<LoginProvider> {
    if google_client_id.is_some() {
        return Some(LoginProvider::Google);
    }
    if microsoft_client_id.is_some() {
        return Some(LoginProvider::Microsoft);
    }
    if generic_client_id.is_some() {
        return Some(LoginProvider::Generic);
    }
    None
}

pub struct LoginParams<'query> {
    pub cli_state: Option<String>,
    pub return_to: Option<&'query str>,
}

// The debug suite enters without CLI parameters, so this entry carries only the return target.
pub async fn login(
    state: &SsoLoginEntryState,
    request: Request,
    provider: LoginProvider,
    return_to: Option<&str>,
) -> Response {
    login_with_params(
        state,
        request,
        provider,
        LoginParams {
            cli_state: None,
            return_to,
        },
    )
    .await
}

pub async fn login_with_params(
    state: &SsoLoginEntryState,
    request: Request,
    provider: LoginProvider,
    params: LoginParams<'_>,
) -> Response {
    let redirect_url = callback_url(state, &request);
    let secure = is_secure_request(&request, &state.trusted_network);
    let cli_state = params.cli_state.as_deref();
    match redirect(
        state,
        provider,
        RedirectTarget {
            url: &redirect_url,
            secure,
            cli_state,
        },
    )
    .await
    {
        Ok(response) => with_return_to(response, state, &request, params.return_to),
        Err(error) => *error,
    }
}

// The debug route supplies its own callback without changing the state and PKCE cookie contract.
pub async fn authorize(
    state: &SsoLoginEntryState,
    provider: LoginProvider,
    redirect_url: &str,
    secure: bool,
) -> Result<Response, Box<Response>> {
    redirect(
        state,
        provider,
        RedirectTarget {
            url: redirect_url,
            secure,
            cli_state: None,
        },
    )
    .await
}

struct RedirectTarget<'target> {
    url: &'target str,
    secure: bool,
    cli_state: Option<&'target str>,
}

async fn redirect(
    state: &SsoLoginEntryState,
    provider: LoginProvider,
    target: RedirectTarget<'_>,
) -> Result<Response, Box<Response>> {
    let (client, discovery) = match provider {
        LoginProvider::Google => {
            let client = google_client(state, target.url)?;
            let url = state
                .google
                .discovery_url
                .as_deref()
                .unwrap_or(GOOGLE_DISCOVERY_URL);
            let source = DiscoverySource::WellKnown(url.to_owned());
            let discovery = fetch_discovery(&client, &state.transport, &source)
                .await
                .map_err(|error| {
                    Box::new(response::oauth_shape(error.response(), &error.to_string()))
                })?;
            (client, discovery)
        }
        LoginProvider::Microsoft => {
            let settings = &state.settings;
            let id = settings
                .providers
                .microsoft_client_id
                .as_deref()
                .unwrap_or_default();
            let client =
                microsoft_sso_client(&settings.microsoft, id, target.url).map_err(|error| {
                    Box::new(response::oauth_shape(error.response(), &error.to_string()))
                })?;
            (client.oauth, client.discovery)
        }
        LoginProvider::Generic => return generic(state, target).await,
    };
    authorization_redirect(
        &client,
        &discovery.authorization_endpoint,
        &state.entropy,
        target.cli_state,
    )
}

// CLI and browser logins must use the same registered callback URL.
fn callback_url(state: &SsoLoginEntryState, request: &Request) -> String {
    let root_path = get_request_root_path(request.extensions(), "");
    let base = RequestHost::read(request.uri(), request.headers()).base_url(&root_path);
    let proxy_base_url = state.custom_urls.proxy_base_url.as_deref();
    get_redirect_url_for_sso(proxy_base_url, &base, &root_path, SSO_CALLBACK_ROUTE, None)
}

fn google_client(
    state: &SsoLoginEntryState,
    redirect_url: &str,
) -> Result<OAuthClient, Box<Response>> {
    let Some(client_secret) = state.settings.google.client_secret.clone() else {
        let error = GoogleSsoError::MissingClientSecret;
        return Err(Box::new(response::oauth_shape(
            error.response(),
            &error.to_string(),
        )));
    };
    Ok(OAuthClient {
        client_id: state
            .settings
            .providers
            .google_client_id
            .clone()
            .unwrap_or_default(),
        client_secret,
        redirect_uri: Some(redirect_url.to_owned()),
        scopes: GOOGLE_SCOPES.iter().copied().map(str::to_owned).collect(),
        allow_insecure_http: state.google.allow_insecure_http,
        additional_headers: HeaderMap::new(),
    })
}

async fn generic(
    state: &SsoLoginEntryState,
    target: RedirectTarget<'_>,
) -> Result<Response, Box<Response>> {
    let settings = &state.settings;
    let generic = generic_sso_settings(&settings.mappings)
        .map_err(|MissingVariable(exception)| Box::new(response::proxy_exception(&exception)))?;
    let client = OAuthClient {
        client_id: settings
            .providers
            .generic_client_id
            .clone()
            .unwrap_or_default(),
        client_secret: generic.client_secret,
        redirect_uri: Some(target.url.to_owned()),
        scopes: generic.scope,
        // SSOProvider(..., allow_insecure_http=True), so its sso_state cookie is never Secure
        allow_insecure_http: true,
        additional_headers: HeaderMap::new(),
    };
    let redirect = generic_sso_redirect_params(target.cli_state, &settings.pkce, &state.entropy)
        .map_err(|_error| Box::new(internal_error()))?;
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
    if let Some(cookie) = bind_pkce(state, &redirect, &mut location, target.secure).await? {
        cookies.push(cookie);
    }
    Ok(response::redirect(location.as_str(), &cookies))
}

// get_generic_sso_redirect_response's PKCE block: the verifier lands first, then the URL params, then the CSRF cookie
async fn bind_pkce(
    state: &SsoLoginEntryState,
    redirect: &GenericSsoRedirect,
    location: &mut Url,
    secure: bool,
) -> Result<Option<String>, Box<Response>> {
    let Some(verifier) = redirect.code_verifier.as_ref() else {
        return Ok(None);
    };
    store_verifier(state, &redirect.params.state, verifier).await?;
    if let Some(pkce) = redirect.params.pkce.as_ref() {
        *location = with_challenge(location, pkce);
    }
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
) -> Result<(), Box<Response>> {
    let key = format!("{PKCE_VERIFIER_CACHE_PREFIX}{state_value}");
    state
        .verifiers
        .store(&key, verifier)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the PKCE verifier could not be stored");
            Box::new(internal_error())
        })
}
