use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::container_ownership::DEFAULT_PROVIDER;
use betterlite_prompts::arguments::json::{Json, Object as JsonObject};

use super::error::ContainerRouteError;
use super::shared::{Guarded, success};
use super::{CREATE_ROUTE, ContainerRoutes};
use crate::api::batch_list_route::request::request_body;
use crate::api::container_file_requests::{
    ContainerProcessingBody, ContainerProcessingReply, ContainerRequestData, ProviderHints,
};
use crate::api::fine_tuning_reply::unauthenticated;
use crate::auth::auth_identity::AuthContext;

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
    let data = match request_body::<JsonObject>(&routes.limits, body).await {
        Ok(data) => data,
        Err(response) => return *response,
    };
    match created(&routes, &parts, &caller, data).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

// create_container: no access check, since a new container has no id yet; the owner is recorded outside the guarded section
async fn created(
    routes: &ContainerRoutes,
    request: &Parts,
    caller: &AuthContext,
    mut fields: JsonObject,
) -> Result<Response, ContainerRouteError> {
    let provider = create_provider(request, &fields);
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
fn create_provider(request: &Parts, fields: &JsonObject) -> String {
    let hints = ProviderHints::from_request(request);
    let body = match fields.get(PROVIDER_FIELD) {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    };
    [hints.header.as_deref(), hints.query.as_deref(), body]
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
        .unwrap_or(DEFAULT_PROVIDER)
        .to_owned()
}
