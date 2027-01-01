use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_ownership::DEFAULT_PROVIDER;
use betterlite_core::api::request_body::{
    DecodedJson, JsonObject as RequestFields, RequestBodyError,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_openai::openai_base_config::Object;
use betterlite_prompts::arguments::json::{Json, Object as JsonObject};

use super::error::ContainerRouteError;
use super::shared::{Guarded, success};
use super::{CREATE_ROUTE, ContainerRoutes};
use crate::api::container_file_requests::{
    ContainerProcessingBody, ContainerProcessingReply, ContainerRequestData, ProviderHints,
};
use crate::api::fine_tuning_reply::unauthenticated;
use crate::api::provider_hints::provider_from_body;
use crate::api::vector_store_routes::validate_destination;
use crate::auth::auth_identity::AuthContext;
use crate::request_body::decode_request_body;

const PROVIDER_FIELD: &str = "custom_llm_provider";
const UNTRACKED: &str = "Container ownership recording failed after upstream create; returning response with untracked ownership";

// POST /v1/containers and /containers
pub(super) async fn create(
    State(routes): State<Arc<ContainerRoutes>>,
    request: Request,
) -> Response {
    let Some(caller) = request.extensions().get::<AuthContext>().cloned() else {
        return unauthenticated();
    };
    let (parts, body) = request.into_parts();
    match created(&routes, &parts, &caller, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn read_body(
    routes: &ContainerRoutes,
    body: Body,
) -> Result<RequestFields, RequestBodyError> {
    let bytes = to_bytes(body, routes.limits.max_json_bytes)
        .await
        .map_err(|_error| RequestBodyError::InvalidJson)?;
    match decode_request_body(&bytes, &routes.limits)? {
        DecodedJson::Parsed { body: fields, .. } => Ok(fields),
        DecodedJson::Unreadable(_) => Err(RequestBodyError::InvalidJson),
    }
}

// create_container: no access check, since a new container has no id yet; the owner is recorded outside the guarded section
async fn created(
    routes: &ContainerRoutes,
    request: &Parts,
    caller: &AuthContext,
    stream: Body,
) -> Result<Response, ContainerRouteError> {
    let input = read_body(routes, stream).await?;
    let provider = create_provider(request, &input)?;
    let raw: Object = input.into_iter().collect();
    if let Err(response) = validate_destination(&raw) {
        return Ok(*response);
    }
    let mut fields: JsonObject = transcode(&raw)?;
    fields.insert(PROVIDER_FIELD.to_owned(), Json::Text(provider.clone()));
    let data = ContainerRequestData::Json(fields);
    let guarded = Guarded {
        routes,
        request,
        caller,
        data: &data,
    };
    let ContainerProcessingReply { headers, body } = guarded.process(CREATE_ROUTE).await?;
    let reply = match body {
        ContainerProcessingBody::Json(reply) => reply,
        bytes @ ContainerProcessingBody::Bytes(_) => return Ok(success(headers, bytes)),
    };
    match routes.owners.record_owner(&reply, caller, &provider).await {
        Ok(recorded) => Ok(success(headers, ContainerProcessingBody::Json(recorded))),
        Err(error) if error.http_status().is_some() => Err(ContainerRouteError::Owner(error)),
        Err(error) => {
            tracing::error!(%error, "{UNTRACKED}");
            Ok(success(headers, ContainerProcessingBody::Json(reply)))
        }
    }
}

// headers, then the query value, then the body value, then "openai"; LiteLLM's `or` skips an empty value at each step
fn create_provider(request: &Parts, fields: &RequestFields) -> Result<String, ContainerRouteError> {
    let hints = ProviderHints::from_request(request);
    if let Some(chosen) = [hints.header, hints.query]
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
    {
        return Ok(chosen);
    }
    match provider_from_body(fields) {
        Some(JsonValue::String(text)) if !text.is_empty() => Ok(text.clone()),
        Some(JsonValue::Null | JsonValue::String(_)) | None => Ok(DEFAULT_PROVIDER.to_owned()),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => Err(ContainerRouteError::Provider),
    }
}
