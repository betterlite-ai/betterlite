use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::{
    HeaderMap, HeaderValue,
    header::{CONTENT_LENGTH, CONTENT_TYPE},
};
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::request_ban_catalog::RequestBanCatalog;
use betterlite_auth::request_body_safety::SafetyError;
use betterlite_auth::request_body_safety::metadata::coerce;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{MediaTypeKind, RequestBodyError, classify_media_type};
use betterlite_core::api::request_form::metadata::{MetadataValue, extract_nested_form_metadata};
use betterlite_core::api::request_form::values::FormValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::api::request_payload::{RequestJson, request_json};
use crate::api::vector_search_routes::search_id;
use crate::api::vector_store_routes::{ACCOUNT_FIELDS, reserved_account, valid_account};
use crate::auth::body_buffering::max_body_bytes;
use crate::auth::failures::unreadable_body_response;
use crate::auth::request_body_safety::{request_object, scan_object};
use crate::error_body::denial_response;
use crate::key_persistence::json::decision_from;
use crate::mcp::oauth_routes::body_failure;
use crate::state::ServerState;

const FALLBACK_FIELDS: [&str; 3] = [
    "fallbacks",
    "context_window_fallbacks",
    "content_policy_fallbacks",
];

// Auth can see an empty form while the vector handler falls back to the original JSON bytes.
pub(super) async fn checked(
    request: Request,
    next: Next,
    path: &str,
    server: &ServerState,
) -> Response {
    let search = match (request.method().as_str(), path, search_id(path)) {
        ("POST", "/v1/vector_stores" | "/vector_stores", None) => false,
        ("POST", _, Some(_)) => true,
        _ => return next.run(request).await,
    };
    let limit = max_body_bytes(&request);
    let (mut parts, stream) = request.into_parts();
    let Ok(body) = to_bytes(stream, limit).await else {
        return unreadable_body_response();
    };
    let Some(bytes) = form_json(&mut parts.headers, body) else {
        return body_failure(&RequestBodyError::UndecodedForm);
    };
    let settings = &server.config.sections.request_body;
    match request_json(&parts, &bytes, settings, &ApiLimits::default()) {
        Err(response) => return *response,
        Ok(RequestJson::NonObject(_)) => {}
        Ok(RequestJson::Object(data)) => {
            let fields = data
                .into_iter()
                .map(|(key, value)| (key, decision_from(&value)))
                .collect();
            if let Err(error) = scan_object(&server.request_body_safety, &fields) {
                return denial_response(&error);
            }
            if let Err(response) = check_accounts(&fields, search) {
                return *response;
            }
        }
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

// Vector dispatch reads raw JSON, so forward the same decoded form that admission checks.
fn form_json(headers: &mut HeaderMap, bytes: Bytes) -> Option<Bytes> {
    let content_type = headers
        .get_all(CONTENT_TYPE)
        .iter()
        .rev()
        .find_map(|value| value.to_str().ok())
        .unwrap_or_default();
    if matches!(classify_media_type(content_type), MediaTypeKind::Form) {
        let fields = request_object(&bytes, content_type)
            .or_else(|| request_object(&bytes, "application/json"))?;
        let encoded = serde_json::to_vec(&fields).ok()?;
        headers.remove(CONTENT_LENGTH);
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        return Some(Bytes::from(encoded));
    }
    Some(bytes)
}

fn check_accounts(fields: &JsonObject, search: bool) -> Result<(), Box<Response>> {
    if !search {
        accounts(fields, search)?;
    }
    let invalid_metadata =
        |error: SafetyError| Box::new(denial_response(&error.into_proxy_exception()));
    let catalog = RequestBanCatalog::pinned();
    for key in catalog.nested_config.into_iter().chain(catalog.metadata) {
        if let Some(container) = coerce(fields.get(key)).map_err(invalid_metadata)? {
            accounts(&container, search)?;
        }
    }
    for key in catalog.metadata {
        bracket_accounts(fields, &format!("{key}["), search)?;
    }
    if let Some(params) = coerce(fields.get("litellm_params")).map_err(invalid_metadata)?
        && let Some(metadata) = coerce(params.get("metadata")).map_err(invalid_metadata)?
    {
        accounts(&metadata, search)?;
    }
    fallback_fields(fields, search)?;
    if let Some(Json::Object(settings)) = fields.get("router_settings_override") {
        fallback_fields(settings, search)?;
    }
    Ok(())
}

fn bracket_accounts(fields: &JsonObject, prefix: &str, search: bool) -> Result<(), Box<Response>> {
    let form = fields
        .iter()
        .filter(|(name, _)| name.starts_with(prefix))
        .map(|(name, value)| (name.clone(), FormValue::Other(value.clone())))
        .collect();
    let (mut tree, _warnings) = extract_nested_form_metadata(&form, prefix);
    for field in ACCOUNT_FIELDS {
        if let Some(node) = tree.shift_remove(field) {
            account(field, &metadata_json(node), search)?;
        }
    }
    Ok(())
}

fn metadata_json(node: MetadataValue) -> Json {
    match node {
        MetadataValue::Leaf(FormValue::Other(value)) => value,
        MetadataValue::Leaf(
            FormValue::Text(_)
            | FormValue::Upload(_)
            | FormValue::Number(_)
            | FormValue::List(_)
            | FormValue::NonFinite(_),
        ) => Json::Null,
        MetadataValue::Object(tree) => Json::Object(
            tree.into_iter()
                .map(|(key, child)| (key, metadata_json(child)))
                .collect(),
        ),
    }
}

fn fallback_fields(fields: &JsonObject, search: bool) -> Result<(), Box<Response>> {
    FALLBACK_FIELDS
        .into_iter()
        .filter_map(|key| fields.get(key))
        .try_for_each(|value| fallback_accounts(value, search))
}

// The shared safety scan already bounds the depth and skips group names in all-list mappings.
fn fallback_accounts(value: &Json, search: bool) -> Result<(), Box<Response>> {
    let Json::List(items) = value else {
        return Ok(());
    };
    for item in items {
        let Json::Object(target) = item else {
            continue;
        };
        if !target.values().all(|child| matches!(child, Json::List(_))) {
            accounts(target, search)?;
        }
        if matches!(target.get("model"), Some(Json::Text(_))) {
            fallback_fields(target, search)?;
        } else {
            for child in target.values() {
                fallback_accounts(child, search)?;
            }
        }
    }
    Ok(())
}

fn accounts(fields: &JsonObject, search: bool) -> Result<(), Box<Response>> {
    ACCOUNT_FIELDS
        .into_iter()
        .filter_map(|name| fields.get_key_value(name))
        .try_for_each(|(name, value)| account(name, value, search))
}

fn account(name: &str, value: &Json, search: bool) -> Result<(), Box<Response>> {
    if search && valid_account(value) {
        return Ok(());
    }
    Err(Box::new(reserved_account(name)))
}
