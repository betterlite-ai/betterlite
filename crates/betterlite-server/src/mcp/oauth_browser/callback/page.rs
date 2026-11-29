use axum::http::StatusCode;
use betterlite_mcp::oauth_state::state_cookie::ClearCookie;

use super::{CallbackParams, CallbackReply};

pub(super) const INCOMPLETE_BODY: &str =
    "<html><body>Authentication incomplete. You can close this window.</body></html>";

pub(super) fn missing_parameters_page(params: &CallbackParams) -> CallbackReply {
    let mut missing: Vec<&str> = Vec::new();
    if params.code.as_deref().is_none_or(str::is_empty) {
        missing.push("code");
    }
    if params.state.as_deref().is_none_or(str::is_empty) {
        missing.push("state");
    }
    let names: Vec<String> = missing.iter().map(|name| format!("'{name}'")).collect();
    let description = format!(
        "Missing authorization {} parameter(s).",
        names.join(" and ")
    );
    error_page("invalid_request", Some(&description), None)
}

pub(super) fn error_page(
    error: &str,
    description: Option<&str>,
    clear: Option<ClearCookie>,
) -> CallbackReply {
    CallbackReply::Page {
        status: StatusCode::BAD_REQUEST,
        body: oauth_error_page(error, description),
        clear,
    }
}

fn oauth_error_page(error: &str, description: Option<&str>) -> String {
    let safe_error = escape_html(if error.is_empty() {
        "unknown_error"
    } else {
        error
    });
    let safe_description = description.map(escape_html).unwrap_or_default();
    let description_html = if safe_description.is_empty() {
        String::new()
    } else {
        format!("<p>{safe_description}</p>")
    };
    format!(
        "<html><body><h2>Authentication failed</h2><p><strong>Error:</strong> {safe_error}</p>{description_html}<p>You can close this window and try again.</p></body></html>"
    )
}

// html.escape(quote=True) needs these five, in this order
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

mod tests;
