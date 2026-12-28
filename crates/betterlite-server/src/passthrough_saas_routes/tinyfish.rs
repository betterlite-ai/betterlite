use std::collections::BTreeSet;
use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::Response;
use betterlite_config::sections::passthrough_request_policies::Settings as PassThroughTimeoutSettings;
use betterlite_core::api::request_body::{MediaTypeKind, classify_media_type};
use betterlite_http::user_url::error::InvalidUrl;
use betterlite_http::user_url::httpx_url::HttpxUrl;
use betterlite_models::decisions::Json;
use betterlite_models::passthrough_policies::generic_timeout::DEFAULT_TIMEOUT_SECONDS;
use percent_encoding::percent_decode_str;
use secrecy::ExposeSecret as _;

use super::body::request_body_bytes;
use super::deps::SaasRouteDeps;
use super::forward::{forward_route, header_value, route_params};
use crate::mcp::oauth_routes::wire::header_text;
use crate::pass_through_logging::tinyfish::{
    TINYFISH_ENVELOPE_FIELDS, TINYFISH_RUN_AUTH_FIELDS, TINYFISH_TIMEOUT_SECONDS,
    is_allowed_tinyfish_endpoint, resolve_tinyfish_api_base,
};
use crate::passthrough_route_helpers::target_url::provider_target_url;
use crate::saml_entrypoints::error::internal_error;
use crate::sso_login_entry::response::detail;

const TINYFISH_PROVIDER: &str = "tinyfish";
const API_KEY_HEADER: &str = "x-api-key";
const JSON_OBJECT_BODY_DETAIL: &str =
    "TinyFish requests must be a JSON object body sent with Content-Type: application/json.";
const MISSING_KEY_DETAIL: &str = "TinyFish API key not found. Set the TINYFISH_API_KEY environment variable or add a deployment with use_in_pass_through: true.";
const ALLOWED_ENDPOINTS: &str = "Allowed: POST /v1/automation/run, POST /v1/automation/run-async, POST /v1/automation/run-sse, GET /v1/runs/{id}, POST /v1/runs/{id}/cancel.";
const AUTOMATION_PREFIX: &str = "/v1/automation/";

pub async fn tinyfish_route(
    State(deps): State<Arc<SaasRouteDeps>>,
    Path(endpoint): Path<String>,
    mut request: Request,
) -> Response {
    let path = match endpoint_path(&endpoint) {
        Ok(path) => path,
        Err(error) => {
            tracing::error!(%error, %endpoint, "the TinyFish endpoint is not a URL path");
            return internal_error();
        }
    };
    let method = request.method().as_str().to_owned();
    if !is_allowed_tinyfish_endpoint(&method, &path) {
        return detail(
            StatusCode::FORBIDDEN,
            &format!(
                "{method} {path} is not an allowed TinyFish Agent passthrough endpoint. {ALLOWED_ENDPOINTS}"
            ),
        );
    }
    if method == "POST"
        && let Some(response) = body_gate(&deps, &path, &mut request).await
    {
        return response;
    }
    forward_target(&deps, request, endpoint).await
}

// the key, the agent base and the stamped headers the relay gets
async fn forward_target(deps: &SaasRouteDeps, request: Request, endpoint: String) -> Response {
    let key = match deps.credentials.provider_key(TINYFISH_PROVIDER, None).await {
        Ok(Some(key)) => key,
        Ok(None) => return detail(StatusCode::UNAUTHORIZED, MISSING_KEY_DETAIL),
        Err(error) => {
            tracing::error!(%error, "the TinyFish pass-through credential lookup failed");
            return internal_error();
        }
    };
    let base = resolve_tinyfish_api_base();
    let target = match provider_target_url(&base, &endpoint) {
        Ok(target) => target,
        Err(error) => {
            tracing::error!(%error, %base, "the TinyFish agent base could not be joined to the endpoint");
            return internal_error();
        }
    };
    let name = HeaderName::from_static(API_KEY_HEADER);
    let mut headers = HeaderMap::new();
    match header_value(&name, key.expose_secret()) {
        Ok(value) => headers.insert(name, value),
        Err(response) => return *response,
    };
    let mut params = route_params(endpoint, target, headers, Some(TINYFISH_PROVIDER), None);
    params.timeout = tinyfish_timeout(deps.passthrough_timeout);
    forward_route(deps, request, params).await
}

// httpx.URL(endpoint).path with a leading slash: the gate and the target read this path, never the raw capture
fn endpoint_path(endpoint: &str) -> Result<String, InvalidUrl> {
    let url = HttpxUrl::parse(endpoint)?;
    let path = if url.path.is_empty() {
        "/"
    } else {
        url.path.as_str()
    };
    let decoded = percent_decode_str(path).decode_utf8_lossy();
    decoded
        .strip_prefix('/')
        .map_or_else(|| Ok(format!("/{decoded}")), |rest| Ok(format!("/{rest}")))
}

// _tinyfish_json_object_field_names: the content type, an empty body, invalid JSON and a non-object all decide
#[must_use]
pub fn tinyfish_body_fields(content_type: &str, bytes: &[u8]) -> Option<BTreeSet<String>> {
    if !content_type.is_empty() && classify_media_type(content_type) != MediaTypeKind::Json {
        return None;
    }
    if bytes.is_empty() {
        return Some(BTreeSet::new());
    }
    let parsed: Json = serde_json::from_slice(bytes).ok()?;
    let Json::Object(fields) = parsed else {
        return None;
    };
    Some(fields.into_keys().collect())
}

// the POST body decides the envelope before the shared account's saved credentials can be used
async fn body_gate(deps: &SaasRouteDeps, path: &str, request: &mut Request) -> Option<Response> {
    let content_type =
        header_text(request.headers(), header::CONTENT_TYPE.as_str()).unwrap_or_default();
    let bytes = match request_body_bytes(request).await {
        Ok(bytes) => bytes,
        Err(response) => return Some(*response),
    };
    let Some(fields) = tinyfish_body_fields(&content_type, &bytes) else {
        return Some(detail(StatusCode::BAD_REQUEST, JSON_OBJECT_BODY_DETAIL));
    };
    envelope_response(&fields).or_else(|| authenticated_response(deps, path, &fields))
}

fn envelope_response(fields: &BTreeSet<String>) -> Option<Response> {
    let rejected = selected(fields, &TINYFISH_ENVELOPE_FIELDS);
    if rejected.is_empty() {
        return None;
    }
    Some(detail(
        StatusCode::BAD_REQUEST,
        &format!(
            "Request fields [{}] are LiteLLM pass-through envelope controls and are not accepted on the TinyFish route. Send the native TinyFish request body; streaming is determined by the endpoint.",
            rejected.join(", ")
        ),
    ))
}

fn authenticated_response(
    deps: &SaasRouteDeps,
    path: &str,
    fields: &BTreeSet<String>,
) -> Option<Response> {
    let blocked = selected(fields, &TINYFISH_RUN_AUTH_FIELDS);
    if blocked.is_empty()
        || !path.starts_with(AUTOMATION_PREFIX)
        || deps.tinyfish_route.allow_authenticated_runs
    {
        return None;
    }
    Some(detail(
        StatusCode::FORBIDDEN,
        &format!(
            "Request fields [{}] run with the shared TinyFish account's saved credentials and are disabled on this proxy. Ask the proxy admin to set TINYFISH_ALLOW_AUTHENTICATED_RUNS=true to allow them.",
            blocked.join(", ")
        ),
    ))
}

fn selected(fields: &BTreeSet<String>, candidates: &[&str]) -> Vec<String> {
    fields
        .iter()
        .filter(|field| candidates.contains(&field.as_str()))
        .cloned()
        .collect()
}

// _tinyfish_route_timeout: a configured operator timeout wins, otherwise the 1500 second run allowance
#[must_use]
pub const fn tinyfish_timeout(settings: PassThroughTimeoutSettings) -> Option<f64> {
    // B3571's section folds an unset timeout into the 600 second default, so only another value is the operator's
    if settings.request_timeout.to_bits() == DEFAULT_TIMEOUT_SECONDS.to_bits() {
        return Some(TINYFISH_TIMEOUT_SECONDS);
    }
    None
}
