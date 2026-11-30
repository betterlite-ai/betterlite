use std::collections::BTreeMap;

use async_trait::async_trait;
use axum::extract::Request;
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resource_hints::bedrock::{COUNT_TOKENS_MARKERS, extract_model};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::JsonObject;
use indexmap::IndexMap;

use crate::api::proxy_endpoint_support::ModelNameCatalog;
use crate::passthrough_processor::{PassthroughCall, PassthroughProcessor};
use crate::passthrough_route_helpers::models::RouterModels;
use crate::passthrough_route_helpers::router_model::uses_router_model;

mod body;
pub mod count_tokens;
pub mod router_model;
mod tests;

// BEDROCK_AGENT_RUNTIME_PASS_THROUGH_ROUTES: the fragments that send an endpoint to the agent runtime host
pub const AGENT_RUNTIME_ROUTES: [&str; 7] = [
    "agents/",
    "knowledgebases/",
    "flows/",
    "retrieveAndGenerate/",
    "rerank/",
    "generateQuery/",
    "optimize-prompt/",
];

// _is_bedrock_agent_runtime_route: a case-sensitive substring test over the whole endpoint
#[must_use]
pub fn is_agent_runtime_route(endpoint: &str) -> bool {
    AGENT_RUNTIME_ROUTES
        .iter()
        .any(|route| endpoint.contains(route))
}

// _is_bedrock_agent_runtime_passthrough_disabled: only the bool true and the string "true" count
#[must_use]
pub fn agent_runtime_disabled(general_settings: &BTreeMap<String, JsonValue>) -> bool {
    match general_settings.get("disable_bedrock_agent_runtime_passthrough") {
        Some(JsonValue::String(text)) => text.trim().to_lowercase() == "true",
        Some(JsonValue::Bool(value)) => *value,
        Some(
            JsonValue::Null | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        )
        | None => false,
    }
}

// The two router reads this route makes: B3618's model-name predicate and B844's model list.
pub trait BedrockRouter: ModelNameCatalog + RouterModels + Send + Sync {}

impl<T> BedrockRouter for T where T: ModelNameCatalog + RouterModels + Send + Sync {}

pub type BedrockProcessor<'deps, Router, Failure> =
    dyn PassthroughProcessor<UserAPIKeyAuth, Router, Error = Failure> + Send + Sync + 'deps;

pub struct BedrockRouteDeps<'deps, Router, Failure> {
    pub processor: &'deps BedrockProcessor<'deps, Router, Failure>,
    pub router: Option<Router>,
    pub tokens: &'deps dyn CountTokensBackend,
}

// What one /bedrock LLM request brings into the module, before the body read.
pub struct BedrockRouteInput<'request> {
    pub endpoint: &'request str,
    pub request: Request,
    pub response: Response,
    pub auth: &'request UserAPIKeyAuth,
}

// BedrockError as handle_bedrock_count_tokens catches it, plus every other failure's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CountTokensFailure {
    Bedrock {
        status: u16,
        message: String,
        response_headers: Option<BTreeMap<String, String>>,
    },
    Other(String),
}

// BedrockCountTokensHandler.handle_count_tokens_request, behind a port so tests and B8641 wire their own.
#[async_trait]
pub trait CountTokensBackend: Send + Sync {
    async fn handle_count_tokens_request(
        &self,
        request_data: &JsonObject,
        litellm_params: &IndexMap<String, JsonValue>,
        resolved_model: &str,
    ) -> Result<JsonValue, CountTokensFailure>;
}

pub async fn bedrock_llm_proxy_route<Router, Failure>(
    mut input: BedrockRouteInput<'_>,
    router: Option<&dyn BedrockRouter>,
    deps: &BedrockRouteDeps<'_, Router, Failure>,
) -> Result<Response, Failure>
where
    Router: Clone + Send + Sync + 'static,
    Failure: Send,
{
    let body = match body::request_json_body(&mut input.request).await {
        Ok(body) => body,
        Err(error) => return Ok(body::failure_response(&error)),
    };
    if COUNT_TOKENS_MARKERS
        .iter()
        .any(|marker| input.endpoint.contains(marker))
    {
        let answer =
            count_tokens::handle_bedrock_count_tokens(input.auth, &body, router, deps.tokens).await;
        return Ok(answer);
    }
    let model = match extract_model(input.endpoint) {
        Ok(model) => model,
        Err(error) => return Ok(count_tokens::detail_response(400_u16, error.to_string())),
    };
    let (parts, _request_body) = input.request.into_parts();
    let routed = RoutedRequest {
        model,
        endpoint: input.endpoint,
        request: parts,
        body,
        response: input.response,
        auth: input.auth,
    };
    dispatch_llm_route(routed, router, deps).await
}

// One /bedrock request after the body read and the model extraction, at the router-or-direct decision.
struct RoutedRequest<'call> {
    model: String,
    endpoint: &'call str,
    request: Parts,
    body: JsonObject,
    response: Response,
    auth: &'call UserAPIKeyAuth,
}

async fn dispatch_llm_route<Router, Failure>(
    routed: RoutedRequest<'_>,
    router: Option<&dyn BedrockRouter>,
    deps: &BedrockRouteDeps<'_, Router, Failure>,
) -> Result<Response, Failure>
where
    Router: Clone + Send + Sync + 'static,
    Failure: Send,
{
    let RoutedRequest {
        model,
        endpoint,
        request,
        body,
        response,
        auth,
    } = routed;
    match router {
        Some(hop) if router_known(Some(hop), &model) => {
            let call = router_model::BedrockRouterModelCall {
                model: &model,
                endpoint,
                request,
                body,
                auth,
            };
            router_model::handle_bedrock_router_model(call, deps).await
        }
        Some(_) | None => {
            tracing::debug!(
                "Bedrock passthrough: Using direct Bedrock model '{model}' for endpoint '{endpoint}'"
            );
            let call = PassthroughCall {
                record: passthrough_record(None, request.method.as_str(), endpoint, body),
                request,
                response_headers: response.headers().clone(),
                key: auth.clone(),
                router: deps.router.clone(),
                model: Some(model),
            };
            deps.processor.process_passthrough(call).await
        }
    }
}

// is_passthrough_request_using_router_model(request_body={"model": model}, llm_router)
fn router_known(router: Option<&dyn BedrockRouter>, model: &str) -> bool {
    let body = JsonValue::Object(
        [(String::from("model"), JsonValue::String(model.to_owned()))]
            .into_iter()
            .collect(),
    );
    let Some(hop) = router else {
        return uses_router_model(&body, None);
    };
    let catalog: &dyn ModelNameCatalog = hop;
    uses_router_model(&body, Some(catalog))
}

// The record both paths build: the router path puts the model first, the direct path has no model key.
pub(super) fn passthrough_record(
    model: Option<&str>,
    method: &str,
    endpoint: &str,
    body: JsonObject,
) -> IndexMap<String, JsonValue> {
    let mut record = IndexMap::new();
    if let Some(model) = model {
        record.insert(String::from("model"), JsonValue::String(model.to_owned()));
    }
    record.insert(String::from("method"), JsonValue::String(method.to_owned()));
    record.insert(
        String::from("endpoint"),
        JsonValue::String(endpoint.to_owned()),
    );
    record.insert(
        String::from("data"),
        JsonValue::Object(body.into_iter().collect()),
    );
    record.insert(
        String::from("custom_llm_provider"),
        JsonValue::String(String::from("bedrock")),
    );
    record
}
