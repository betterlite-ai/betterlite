use axum::extract::Request;
use axum::response::Response;
use betterlite_auth::saml_provider::provider::ProviderUrls;

use crate::saml_entrypoints::error::provider_error_response;
use crate::sso_return_targets::callback::get_redirect_url_for_sso;
use crate::sso_return_targets::cookie::is_secure_request;
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_base::request_host::RequestHost;

use super::response;
use super::state::SsoLoginEntryState;

const SAML_CALLBACK_ROUTE: &str = "sso/saml/callback";
const SAML_METADATA_ROUTE: &str = "sso/saml/metadata";
const AUTHN_COOKIE: &str = "litellm_saml_authn";
const AUTHN_COOKIE_MAX_AGE_SECONDS: i64 = 600;

// SAMLAuthHandler.build_login_redirect: return_to travels as the RelayState, and the request id goes into a cookie
pub async fn login(
    state: &SsoLoginEntryState,
    request: Request,
    return_to: Option<&str>,
) -> Response {
    let urls = provider_urls(state, &request);
    let secure = is_secure_request(&request, &state.trusted_network);
    let relay_state = return_to.unwrap_or_default();
    match state.saml.login(&urls, relay_state).await {
        Ok(redirect) => response::redirect(
            &redirect.location,
            &[authn_cookie(&redirect.request_id, secure)],
        ),
        Err(error) => provider_error_response(&error),
    }
}

// SAMLAuthHandler._metadata_url and _acs_url through the custom-url rules both routes share
fn provider_urls(state: &SsoLoginEntryState, request: &Request) -> ProviderUrls {
    let root_path = get_request_root_path(request.extensions(), "");
    let base = RequestHost::read(request.uri(), request.headers()).base_url(&root_path);
    let proxy_base_url = state.custom_urls.proxy_base_url.as_deref();
    ProviderUrls {
        metadata_url: get_redirect_url_for_sso(
            proxy_base_url,
            &base,
            &root_path,
            SAML_METADATA_ROUTE,
            None,
        ),
        acs_url: get_redirect_url_for_sso(
            proxy_base_url,
            &base,
            &root_path,
            SAML_CALLBACK_ROUTE,
            None,
        ),
    }
}

// Starlette's set_cookie order, with SameSite=None only beside Secure
fn authn_cookie(request_id: &str, secure: bool) -> String {
    let same_site = if secure { "none; Secure" } else { "lax" };
    format!(
        "{AUTHN_COOKIE}={request_id}; HttpOnly; Max-Age={AUTHN_COOKIE_MAX_AGE_SECONDS}; Path=/; SameSite={same_site}"
    )
}
