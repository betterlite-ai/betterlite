use axum::body::Body;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_input_content::is_truthy;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_openai::openai_base_config::Object as JsonMap;

use self::model::{apply_aliases, apply_cli_overrides, select_model};
use super::EndpointCall;
use super::failure::{self, CALL_ID_FIELD, CALL_ID_HEADER, hidden_text};
use super::ports::{
    AdapterAnswer, AdapterCall, AdapterRoute, CompletionService, CustomHeaderCall, EnrichCall,
    RequestView, RouterFacts,
};
use super::read_request_body;
use crate::guardrails::callback_caps::errors::ProxyException;
use crate::pre_call::rewrites::resolve_call_id;

mod model;

const CALL_TYPE: &str = "text_completion";
const MODEL_FIELD: &str = "model";
const ADAPTER_ID_FIELD: &str = "adapter_id";

struct CompletionOutcome {
    body: JsonValue,
    headers: HeaderMap,
}

// chat_completion_pass_through_endpoint: the adapter branch's endpoint function
pub(super) async fn chat_completion_endpoint(
    service: &CompletionService,
    adapter_id: &str,
    call: EndpointCall<'_>,
) -> Result<Response, ProxyException> {
    let request = call.request;
    let key = call.auth;
    let call_id = header_call_id(request);
    let mut data = JsonMap::new();
    data.insert(CALL_ID_FIELD.to_owned(), JsonValue::String(call_id.clone()));
    let outcome = complete(service, adapter_id, request, key, &mut data).await;
    match outcome {
        Ok(answer) => with_body(call.response, answer),
        Err(error) => Err(failure::rebuilt(service, key, &call_id, error, &data).await),
    }
}

async fn complete(
    service: &CompletionService,
    adapter_id: &str,
    request: &mut Request,
    key: &UserAPIKeyAuth,
    data: &mut JsonMap,
) -> Result<CompletionOutcome, ProxyException> {
    let call_id = data
        .get(CALL_ID_FIELD)
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
        .unwrap_or_default();
    read_body(request, data, &call_id).await?;
    data.insert(
        ADAPTER_ID_FIELD.to_owned(),
        JsonValue::String(adapter_id.to_owned()),
    );
    select_model(service, data)?;
    enrich(service, request, key, data).await?;
    apply_cli_overrides(service, data);
    apply_aliases(service, key, data);
    let hooked = service
        .runtime
        .pre_call_hook(key, data.clone(), CALL_TYPE)
        .await?;
    *data = hooked;
    let answer = route(service, data).await?;
    finish(service, key, &call_id, answer).await
}

// await request.body(), then json.loads(body) | {"litellm_call_id": call_id}
async fn read_body(
    request: &mut Request,
    data: &mut JsonMap,
    call_id: &str,
) -> Result<(), ProxyException> {
    let bytes = read_request_body(request).await?;
    let parsed: JsonValue = serde_json::from_slice(&bytes).map_err(|source| {
        failure::with_status(format!("the request body is not JSON: {source}"), 400_u16)
    })?;
    let JsonValue::Object(fields) = parsed else {
        return Err(failure::with_status(
            "the request body must be a JSON object".to_owned(),
            400_u16,
        ));
    };
    for (name, value) in fields {
        data.insert(name, value);
    }
    data.insert(
        CALL_ID_FIELD.to_owned(),
        JsonValue::String(call_id.to_owned()),
    );
    Ok(())
}

async fn enrich(
    service: &CompletionService,
    request: &Request,
    key: &UserAPIKeyAuth,
    data: &mut JsonMap,
) -> Result<(), ProxyException> {
    let enriched = service
        .runtime
        .add_litellm_data(EnrichCall {
            data: data.clone(),
            request: RequestView {
                method: request.method(),
                uri: request.uri(),
                headers: request.headers(),
            },
            key,
            general_settings: &service.general_settings,
            version: service.version.as_deref(),
            proxy_config: &service.proxy_config,
        })
        .await?;
    *data = enriched;
    Ok(())
}

async fn route(
    service: &CompletionService,
    data: &JsonMap,
) -> Result<AdapterAnswer, ProxyException> {
    let model = data
        .get(MODEL_FIELD)
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let facts = service.runtime.router();
    let Some(selected) = select_route(service, facts.as_ref(), model, data) else {
        let missing = ProxyModelNotFoundError::new("completion", model, false);
        return Err(failure::with_status(
            missing.detail.error,
            ProxyModelNotFoundError::STATUS.as_u16(),
        ));
    };
    service
        .runtime
        .adapter_completion(AdapterCall {
            route: selected,
            data,
        })
        .await
}

// the five routing branches in LiteLLM's order, the user_model fallback last before ProxyModelNotFoundError
fn select_route(
    service: &CompletionService,
    facts: Option<&RouterFacts>,
    model: &str,
    data: &JsonMap,
) -> Option<AdapterRoute> {
    if data.contains_key("api_key") {
        return Some(AdapterRoute::Direct);
    }
    if facts.is_some() && service.runtime.is_recognized_model(model) {
        return Some(AdapterRoute::Router);
    }
    if facts.is_some_and(|router| {
        router.model_names.iter().all(|name| name != model)
            && (router.has_default_deployment || router.pattern_count > 0)
    }) {
        return Some(AdapterRoute::Router);
    }
    if facts.is_some_and(|router| router.deployment_names.iter().any(|name| name == model)) {
        return Some(AdapterRoute::RouterDeployment);
    }
    service.user_model.is_some().then_some(AdapterRoute::Direct)
}

async fn finish(
    service: &CompletionService,
    key: &UserAPIKeyAuth,
    call_id: &str,
    answer: AdapterAnswer,
) -> Result<CompletionOutcome, ProxyException> {
    let hidden = answer.hidden_params.unwrap_or_default();
    let model_id = hidden_text(&hidden, "model_id");
    let cache_key = hidden_text(&hidden, "cache_key");
    let api_base = hidden_text(&hidden, "api_base");
    // LiteLLM's `_hidden_params.get("response_cost") or ""` keeps only truthy values
    let hidden_cost = hidden.get("response_cost").cloned();
    let cost = hidden_cost.filter(|value| is_truthy(Some(value)));
    service
        .runtime
        .update_request_status(call_id, "success")
        .await;
    let headers = service.runtime.custom_headers(CustomHeaderCall {
        key,
        model_id: model_id.as_deref(),
        cache_key: cache_key.as_deref(),
        api_base: api_base.as_deref(),
        version: service.version.as_deref(),
        response_cost: cost.as_ref(),
    })?;
    Ok(CompletionOutcome {
        body: answer.body,
        headers,
    })
}

fn with_body(
    mut response: Response,
    outcome: CompletionOutcome,
) -> Result<Response, ProxyException> {
    let bytes = serde_json::to_vec(&outcome.body).map_err(|source| {
        failure::with_status(
            format!("the completion response cannot be serialized: {source}"),
            500_u16,
        )
    })?;
    *response.body_mut() = Body::from(bytes);
    response.headers_mut().extend(outcome.headers);
    response
        .headers_mut()
        .entry(CONTENT_TYPE)
        .or_insert(HeaderValue::from_static("application/json"));
    Ok(response)
}

fn header_call_id(request: &Request<Body>) -> String {
    let header = request
        .headers()
        .get(CALL_ID_HEADER)
        .and_then(|value| value.to_str().ok());
    resolve_call_id(header)
}
