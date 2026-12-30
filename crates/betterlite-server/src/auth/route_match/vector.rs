use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::request_ban_catalog::RequestBanCatalog;
use betterlite_auth::request_body_safety::SafetyError;
use betterlite_auth::request_body_safety::metadata::coerce;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::api::request_payload::{RequestJson, request_json};
use crate::api::vector_search_routes::search_id;
use crate::api::vector_store_routes::{ACCOUNT_FIELDS, reserved_account, valid_account};
use crate::auth::body_buffering::max_body_bytes;
use crate::auth::failures::unreadable_body_response;
use crate::auth::request_body_safety::scan_object;
use crate::error_body::denial_response;
use crate::key_persistence::json::decision_from;
use crate::state::ServerState;

// Auth can see an empty form while the vector handler falls back to the original JSON bytes.
pub(super) async fn checked(
    request: Request,
    next: Next,
    path: &str,
    server: &ServerState,
) -> Response {
    let search = match (request.method(), path) {
        (&Method::POST, "/v1/vector_stores" | "/vector_stores") => false,
        (&Method::POST, candidate) if search_id(candidate).is_some() => true,
        _ => return next.run(request).await,
    };
    let limit = max_body_bytes(&request);
    let (parts, stream) = request.into_parts();
    let Ok(bytes) = to_bytes(stream, limit).await else {
        return unreadable_body_response();
    };
    let settings = &server.config.sections.request_body;
    match request_json(&parts, &bytes, settings, &ApiLimits::default()) {
        Err(response) => return *response,
        Ok(RequestJson::NonObject(_)) => {}
        Ok(RequestJson::Object(data)) => {
            let fields = data
                .iter()
                .map(|(key, value)| (key.clone(), decision_from(value)))
                .collect();
            if let Err(error) = scan_object(&server.request_body_safety, &fields) {
                return denial_response(&error);
            }
            if !search
                && let Some(field) = ACCOUNT_FIELDS
                    .into_iter()
                    .find(|field| data.contains_key(*field))
            {
                return reserved_account(field);
            }
            if let Err(response) = nested_accounts(&fields, search) {
                return *response;
            }
        }
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

fn nested_accounts(fields: &JsonObject, search: bool) -> Result<(), Box<Response>> {
    let invalid_metadata =
        |error: SafetyError| Box::new(denial_response(&error.into_proxy_exception()));
    let catalog = RequestBanCatalog::pinned();
    for key in catalog.nested_config.into_iter().chain(catalog.metadata) {
        if let Some(container) = coerce(fields.get(key)).map_err(invalid_metadata)? {
            accounts(&container, search)?;
        }
    }
    for key in catalog.metadata {
        for field in ACCOUNT_FIELDS {
            let prefix = format!("{key}[{field}]");
            if let Some(value) = fields.get(&prefix) {
                account(field, value, search)?;
            }
            let nested = format!("{prefix}[");
            if fields.keys().any(|name| name.starts_with(&nested)) {
                return Err(Box::new(reserved_account(field)));
            }
        }
    }
    if let Some(params) = coerce(fields.get("litellm_params")).map_err(invalid_metadata)?
        && let Some(metadata) = coerce(params.get("metadata")).map_err(invalid_metadata)?
    {
        accounts(&metadata, search)?;
    }
    for key in [
        "fallbacks",
        "context_window_fallbacks",
        "content_policy_fallbacks",
        "router_settings_override",
    ] {
        if let Some(value) = fields.get(key) {
            fallback_accounts(value, search)?;
        }
    }
    Ok(())
}

fn fallback_accounts(value: &Json, search: bool) -> Result<(), Box<Response>> {
    match value {
        Json::Object(fields) => {
            accounts(fields, search)?;
            for child in fields.values() {
                fallback_accounts(child, search)?;
            }
        }
        Json::List(items) => {
            for item in items {
                fallback_accounts(item, search)?;
            }
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) => {}
    }
    Ok(())
}

fn accounts(fields: &JsonObject, search: bool) -> Result<(), Box<Response>> {
    for name in ACCOUNT_FIELDS {
        if let Some(value) = fields.get(name) {
            account(name, value, search)?;
        }
    }
    Ok(())
}

fn account(name: &str, value: &Json, search: bool) -> Result<(), Box<Response>> {
    if search && valid_account(value) {
        return Ok(());
    }
    Err(Box::new(reserved_account(name)))
}
