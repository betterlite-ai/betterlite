use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;

use crate::saml_entrypoints::error::internal_error;
use crate::sso_return_targets::SsoReturnTargetError;
use crate::sso_return_targets::cookie::{is_secure_request, persist_return_to_cookie};

use super::response;
use super::state::SsoLoginEntryState;

pub const SSO_STATE_COOKIE: &str = "sso_state";
pub const OAUTH_STATE_COOKIE: &str = "litellm_oauth_state";
pub const OAUTH_STATE_MAX_AGE_SECONDS: i64 = 600;

// http.cookies' legal and unescaped character sets, in the order _quote checks them
const LEGAL_COOKIE_CHARS: &str = "!#$%&'*+-.^_`|~:";
const UNESCAPED_COOKIE_CHARS: &str = " ()/<=>?@[]{}";

// set_cookie in SimpleCookie's alphabetical attribute order: fastapi_sso's sso_state carries no max-age
#[must_use]
pub fn state_cookie(name: &str, value: &str, max_age: Option<i64>, secure: bool) -> String {
    let text = cookie_text(value);
    let age_text = max_age.map_or_else(String::new, |seconds| format!("Max-Age={seconds}; "));
    let secure_text = if secure { "; Secure" } else { "" };
    format!("{name}={text}; HttpOnly; {age_text}Path=/; SameSite=lax{secure_text}")
}

// Starlette's SimpleCookie text for a value: a legal token stays bare, anything else is quoted and octal escaped
#[must_use]
pub fn cookie_text(value: &str) -> String {
    let legal = !value.is_empty()
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || LEGAL_COOKIE_CHARS.contains(character)
        });
    if legal {
        return value.to_owned();
    }
    let mut quoted = String::with_capacity(value.len().saturating_add(2));
    quoted.push('"');
    for character in value.chars() {
        push_escaped(&mut quoted, character);
    }
    quoted.push('"');
    quoted
}

// _Translator: a quote and a backslash take one backslash, and every other code point below 256 outside the unescaped set becomes octal
fn push_escaped(text: &mut String, character: char) {
    if character == '"' || character == '\\' {
        text.push('\\');
        text.push(character);
        return;
    }
    let code = u32::from(character);
    let unescaped = character.is_ascii_alphanumeric()
        || LEGAL_COOKIE_CHARS.contains(character)
        || UNESCAPED_COOKIE_CHARS.contains(character);
    if code >= 256 || unescaped {
        text.push(character);
        return;
    }
    text.push('\\');
    for shift in [6_u32, 3, 0] {
        let digit = u8::try_from((code >> shift) & 0o7).unwrap_or_default();
        text.push(char::from(b'0'.wrapping_add(digit)));
    }
}

// _persist_return_to_cookie on the OAuth and password branches: the cookie, or the error its parse raises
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
