use std::collections::BTreeMap;

use axum::body::{Body, Bytes};
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::budget_primitives::carried::carried_metadata;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
use betterlite_core::api::request_body::{
    JsonObject as BodyFields, RequestBodyError, RequestBodyInput,
};
use betterlite_core::api::request_form::values::FormParts;
use betterlite_core::api::request_intake::input::{IntakePrincipal, RequestIntakeInput};
use betterlite_core::api::request_setup::input::{ClientAddress, RequestSetupInput};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;

use super::{RagRoutes, failed};
use crate::api::request_intake::IntakeCaller;
use crate::api::request_intake::request::request_facts;
use crate::auth::body_buffering::{BufferError, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::mcp::oauth_routes::body_failure;
use crate::request_body::read_request_body;
use crate::request_form::{RequestFormError, decode_request_form};

// Apply the same bound and errors as B003 even when the caller is already authenticated.
pub(super) async fn buffer(state: &RagRoutes, incoming: Body) -> Result<Bytes, Box<Response>> {
    let limit = state.limits().max_json_bytes;
    read_body(incoming, limit).await.map_err(|error| {
        let response = match error {
            BufferError::TooLarge { observed } => body_too_large_response(observed, limit),
            BufferError::Unreadable(_) => unreadable_body_response(),
        };
        Box::new(response)
    })
}

pub(super) fn multipart(
    bytes: &[u8],
    content_type: &str,
    limits: &ApiLimits,
) -> Result<FormParts, Box<Response>> {
    decode_request_form(bytes, content_type.as_bytes(), limits).map_err(|error| {
        let cause = match error {
            RequestFormError::BodyTooLarge => {
                RequestBodyError::Limit(ApiLimitError::JsonTooLarge {
                    observed: bytes.len().max(content_type.len()),
                    limit: limits.max_json_bytes,
                })
            }
            RequestFormError::RequestBody(source) => source,
            RequestFormError::TooManyParts
            | RequestFormError::ContentType
            | RequestFormError::InvalidBody
            | RequestFormError::MissingName
            | RequestFormError::UnsupportedContentType(_) => RequestBodyError::UndecodedForm,
        };
        Box::new(body_failure(&cause))
    })
}

pub(super) fn body(
    state: &RagRoutes,
    parts: &Parts,
    bytes: &[u8],
) -> Result<BodyFields, Box<Response>> {
    let input = RequestBodyInput {
        method: parts.method.to_string(),
        route_path: parts.uri.path().to_owned(),
        headers: parts
            .headers
            .iter()
            .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
            .collect(),
        body: bytes.to_vec(),
        query_params: BTreeMap::new(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    };
    read_request_body(
        &input,
        &state.server.config.sections.request_body,
        &state.limits(),
    )
    .map(|result| result.body)
    .map_err(|error| Box::new(body_failure(&error)))
}

pub(super) fn metadata(
    state: &RagRoutes,
    operation: &str,
    caller: &IntakeCaller,
    key: &UserAPIKeyAuth,
) -> Result<JsonObject, Box<Response>> {
    let facts = request_facts(caller, &JsonObject::new());
    let client = ClientAddress {
        forwarded_for: facts.headers.get("x-forwarded-for").cloned(),
        client_host: facts.client_host.clone(),
    };
    let principal = principal(key).map_err(|error| failed(operation, error.to_string()))?;
    let budget = carried_metadata(key).map_err(|error| failed(operation, error.to_string()))?;
    let input = RequestIntakeInput {
        request: facts,
        principal: principal.clone(),
        version: Some(state.version.clone()),
        carried_budget: budget
            .into_iter()
            .map(|(name, raw)| serde_json::from_str(raw.get()).map(|value| (name, value)))
            .collect::<Result<_, _>>()
            .map_err(|error| failed(operation, error.to_string()))?,
        data: JsonObject::new(),
    };
    let intake = state
        .server
        .request_intake
        .run(input)
        .map_err(|error| Box::new(failed(operation, error.to_string())))?;
    state
        .server
        .request_setup
        .run(RequestSetupInput {
            client,
            principal,
            data: intake.data,
            source: JsonObject::new(),
            metadata_variable_name: intake.metadata_variable_name,
        })
        .map(|result| result.data)
        .map_err(|error| Box::new(failed(operation, error.to_string())))
}

// Flattened budget decimals accept an omitted field but reject a null.
fn principal(key: &UserAPIKeyAuth) -> Result<IntakePrincipal, serde_json::Error> {
    let mut fields: Object = serde_json::from_value(serde_json::to_value(key)?)?;
    fields.retain(|_name, value| !value.is_null());
    let mut principal: IntakePrincipal = serde_json::from_value(serde_json::to_value(fields)?)?;
    principal.via_virtual_key = true;
    Ok(principal)
}
