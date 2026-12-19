pub(crate) mod introspect;
pub(crate) mod revoke;
pub(crate) mod token;

mod reply;
mod tests;

use axum::Json;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::mcp_bearer_credentials::Settings as SigningConfig;
use betterlite_core::api::request_form::values::FormParts;
use betterlite_mcp::gateway_token::support::SigningSetup;
use betterlite_mcp::session_credentials::resolve_session_signing_keys;
use secrecy::SecretString;

use crate::mcp::oauth_routes::text_response;
use betterlite_server_base::request_form::{
    URLENCODED_FORM_CONTENT_TYPES, last_value, read_form, validation_body,
};

pub(crate) const TOKEN_PATH: &str = "/token";
pub(crate) const NAMED_TOKEN_PATH: &str = "/{mcp_server_name}/token";
pub(crate) const REVOKE_PATH: &str = "/revoke";
pub(crate) const INTROSPECT_PATH: &str = "/introspect";

const SERVER_NOT_FOUND: &str = "MCP server not found";

fn signing_setup(master_key: Option<&SecretString>, signing: &SigningConfig) -> SigningSetup {
    let Some(key) = master_key else {
        return SigningSetup::NoMasterKey;
    };
    match resolve_session_signing_keys(key, signing) {
        Ok(keys) => SigningSetup::Ready(keys),
        Err(error) => SigningSetup::Invalid(error),
    }
}

// The encoded form plus FastAPI's required Form(...) fields; the failure is boxed for result_large_err.
async fn required_form(
    request: Request,
    fields: &[&'static str],
) -> Result<FormParts, Box<Response>> {
    let form = read_form(request, URLENCODED_FORM_CONTENT_TYPES)
        .await
        .map_err(|error| Box::new(text_response(error.detail().to_owned())))?;
    if let Some(response) = missing_fields(&form, fields) {
        return Err(Box::new(response));
    }
    Ok(form)
}

// One validation entry per missing field, in declared order.
fn missing_fields(form: &FormParts, required: &[&'static str]) -> Option<Response> {
    let missing: Vec<&'static str> = required
        .iter()
        .copied()
        .filter(|field| last_value(form, field).is_none())
        .collect();
    if missing.is_empty() {
        return None;
    }
    Some(
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(validation_body(&missing)),
        )
            .into_response(),
    )
}
