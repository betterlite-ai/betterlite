use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;

use crate::saml_entrypoints::error::internal_error;
use crate::sso_return_targets::SsoReturnTargetError;
use crate::sso_return_targets::cookie::{persist_return_to_cookie, quoted_cookie_value};

use super::response;
use super::state::SsoLoginEntryState;

pub const SSO_STATE_COOKIE: &str = "sso_state";
pub const OAUTH_STATE_COOKIE: &str = "litellm_oauth_state";
pub const OAUTH_STATE_MAX_AGE_SECONDS: i64 = 600;

// set_cookie in SimpleCookie's alphabetical attribute order: fastapi_sso's sso_state carries no max-age
#[must_use]
pub fn state_cookie(name: &str, value: &str, max_age: Option<i64>, secure: bool) -> String {
    let text = quoted_cookie_value(value);
    let age_text = max_age.map_or_else(String::new, |seconds| format!("Max-Age={seconds}; "));
    let secure_text = if secure { "; Secure" } else { "" };
    format!("{name}={text}; HttpOnly; {age_text}Path=/; SameSite=lax{secure_text}")
}

// _persist_return_to_cookie on the OAuth and password branches: the cookie, or the error its parse raises
#[must_use]
pub fn with_return_to(
    mut response: Response,
    state: &SsoLoginEntryState,
    request: &Request,
    return_to: Option<&str>,
) -> Response {
    let control_plane_url = state.settings.login_return.control_plane_url.as_deref();
    let persisted = persist_return_to_cookie(
        &mut response,
        return_to,
        control_plane_url,
        request,
        &state.trusted_network,
    );
    if let Err(error) = persisted {
        return return_to_error(&error);
    }
    response
}

// LiteLLM's helper only swallows the origin mismatch, so a return_to its URL parser rejects is answered as the 400 it is
fn return_to_error(error: &SsoReturnTargetError) -> Response {
    tracing::warn!(%error, "the SSO return target could not be stored");
    let shape = error.response();
    if shape.status == 400 {
        return response::detail(StatusCode::BAD_REQUEST, &error.to_string());
    }
    internal_error()
}
