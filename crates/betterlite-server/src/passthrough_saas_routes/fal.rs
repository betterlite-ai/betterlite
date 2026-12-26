use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use betterlite_core::api::fal::pricing::{fal_ai_passthrough_cost, fal_ai_queue_base};
use betterlite_core::api::request_body::{JsonObject, RequestBodyError};
use betterlite_core::cost::image_dispatch::options::OptionalParams;
use betterlite_models::decisions::Json;
use secrecy::ExposeSecret as _;

use super::body::{JsonBodyError, request_json_body};
use super::deps::SaasRouteDeps;
use super::forward::{forward_route, header_value, route_params};
use crate::mcp::oauth_routes::body_failure;
use crate::passthrough_route_helpers::target_url::provider_target_url;
use crate::saml_entrypoints::error::internal_error;
use crate::sso_login_entry::response::detail;

const FAL_PROVIDER: &str = "fal_ai";
const MISSING_KEY_DETAIL: &str =
    "FAL_AI_API_KEY is not set and no fal_ai pass-through deployment credentials are configured";

pub async fn fal_ai_route(
    State(deps): State<Arc<SaasRouteDeps>>,
    Path(endpoint): Path<String>,
    mut request: Request,
) -> Response {
    let target = match queue_target(&deps, &endpoint) {
        Ok(target) => target,
        Err(response) => return *response,
    };
    let key = match deps.credentials.provider_key(FAL_PROVIDER, None).await {
        Ok(Some(key)) => key,
        Ok(None) => return detail(StatusCode::UNAUTHORIZED, MISSING_KEY_DETAIL),
        Err(error) => {
            tracing::error!(%error, "the Fal pass-through credential lookup failed");
            return internal_error();
        }
    };
    if !endpoint.contains("/requests/")
        && let Some(response) = unpriced_response(&deps, &endpoint, &mut request).await
    {
        return response;
    }
    let mut headers = HeaderMap::new();
    match header_value(
        &header::AUTHORIZATION,
        &format!("Key {}", key.expose_secret()),
    ) {
        Ok(value) => headers.insert(header::AUTHORIZATION, value),
        Err(response) => return *response,
    };
    let params = route_params(endpoint, target, headers, Some(FAL_PROVIDER), Some(false));
    forward_route(&deps, request, params).await
}

// _fal_target: B1531's queue base, defaulted and joined to the endpoint path by B3618
fn queue_target(deps: &SaasRouteDeps, endpoint: &str) -> Result<String, Box<Response>> {
    let base = fal_ai_queue_base(deps.fal_queue_base.as_deref());
    provider_target_url(&base, endpoint).map_err(|error| {
        tracing::error!(%error, %base, "the Fal queue base could not be joined to the endpoint");
        Box::new(internal_error())
    })
}

// the body prices the request unless the path polls a submitted one; only a priced request may be submitted
async fn unpriced_response(
    deps: &SaasRouteDeps,
    endpoint: &str,
    request: &mut Request,
) -> Option<Response> {
    let body = match request_json_body(request).await {
        Ok(body) => body,
        Err(JsonBodyError::NotAnObject) => {
            return Some(body_failure(&RequestBodyError::NotAnObject));
        }
        Err(JsonBodyError::Response(response)) => return Some(*response),
    };
    let params = match optional_params(body) {
        Ok(params) => params,
        Err(response) => return Some(*response),
    };
    match fal_ai_passthrough_cost(endpoint, &params, deps.prices.as_ref()) {
        Ok(Some(_price)) => None,
        Ok(None) => Some(detail(
            StatusCode::BAD_REQUEST,
            &format!(
                "fal_ai/{endpoint} has no pricing entry for this request; only priced Fal requests can be submitted through /fal_ai"
            ),
        )),
        Err(error) => {
            tracing::error!(%error, %endpoint, "the Fal request could not be priced");
            Some(internal_error())
        }
    }
}

// B1100's map in B1531's key order and typed values; every JSON value has a Json shape
fn optional_params(body: JsonObject) -> Result<OptionalParams, Box<Response>> {
    let mut params = OptionalParams::with_capacity(body.len());
    for (name, value) in body {
        let converted: Json = serde_json::from_value(value).map_err(|error| {
            tracing::error!(%error, %name, "the Fal request body field is not JSON");
            Box::new(internal_error())
        })?;
        params.insert(name, converted);
    }
    Ok(params)
}
