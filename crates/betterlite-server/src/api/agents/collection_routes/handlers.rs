use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Extension, MatchedPath, Path, Request, State};
use axum::http::Method;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::agents::json::AgentJson as JsonValue;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::llm_api_exception::LlmApiFailure;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::auth::request_body_safety::scan_object;
use crate::error_body::denial_response;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use crate::state::ServerState;

use super::processing::{AgentCall, AgentOperation};
use super::{AGENT_VERSIONS_PATH, AgentCollectionState, body, guards, merge};

// which LiteLLM handler a request reached, with the path name the item routes carry
struct AgentRoute {
    operation: AgentOperation,
    name: Option<String>,
}

// the five agent routes share one handler; the path name, the matched pattern and the method pick the operation
pub(super) async fn agent<K>(
    State(state): State<AgentCollectionState<K>>,
    Extension(context): Extension<AuthContext>,
    Extension(key): Extension<K>,
    name: Option<Path<String>>,
    request: Request,
) -> Response
where
    K: Clone + Send + Sync + 'static,
{
    let versions = request
        .extensions()
        .get::<MatchedPath>()
        .is_some_and(|matched| matched.as_str() == AGENT_VERSIONS_PATH);
    let operation = match (&name, versions) {
        (Some(_), true) => AgentOperation::ListVersions,
        (Some(_), false) if request.method() == Method::DELETE => AgentOperation::Delete,
        (Some(_), false) => AgentOperation::Get,
        (None, _) if request.method() == Method::POST => AgentOperation::Create,
        (None, _) => AgentOperation::List,
    };
    let route = AgentRoute {
        operation,
        name: name.map(|Path(segment)| segment),
    };
    serve(&state, &context, &key, &route, request).await
}

// the shared tail of every route: read the body the create route carries, build the data, then scan, guard and process
async fn serve<K>(
    state: &AgentCollectionState<K>,
    context: &AuthContext,
    key: &K,
    route: &AgentRoute,
    request: Request,
) -> Response
where
    K: Send + Sync,
{
    let (parts, request_body) = request.into_parts();
    let query_params = merge::query_values(parts.uri.query());
    let data = if route.operation == AgentOperation::Create {
        match create_data(request_body, &parts, &query_params, state).await {
            Ok(data) => data,
            Err(response) => return *response,
        }
    } else {
        route_data(route, &query_params)
    };
    if let Some(refused) = template_refusal(&parts, &data) {
        return refused;
    }
    let call = Guarded {
        state,
        context,
        key,
        parts: &parts,
        operation: route.operation,
    };
    guarded(call, data).await
}

// create reads the body through _read_request_body's rules first; its refusal is boxed because a Response dwarfs the data
async fn create_data<K>(
    request_body: Body,
    parts: &Parts,
    query_params: &BTreeMap<String, String>,
    state: &AgentCollectionState<K>,
) -> Result<JsonMap, Box<Response>>
where
    K: Send + Sync,
{
    let limit = state.limits.max_json_bytes;
    let bytes = match read_body(request_body, limit).await {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => {
            return Err(Box::new(body_too_large_response(observed, limit)));
        }
        Err(BufferError::Unreadable(_reason)) => {
            return Err(Box::new(unreadable_body_response()));
        }
    };
    let mut data = match body::read_json_body(
        parts,
        query_params,
        bytes.as_ref(),
        &state.request_body,
        &state.limits,
    ) {
        Ok(data) => data,
        Err(error) => return Err(Box::new(body::failure(&error))),
    };
    merge::merge_body_template(&mut data);
    merge::default_provider(&mut data);
    Ok(data)
}

// the list and item routes start from the fixed provider and the path name, then merge the query template
fn route_data(route: &AgentRoute, query_params: &BTreeMap<String, String>) -> JsonMap {
    let mut data = JsonMap::new();
    if let Some(name) = &route.name {
        data.insert(String::from("name"), JsonValue::String(name.clone()));
    }
    data.insert(
        String::from(merge::PROVIDER_FIELD),
        JsonValue::String(String::from(merge::PROVIDER_DEFAULT)),
    );
    merge::merge_query_params_into_data(&mut data, query_params);
    data
}

// LiteLLM scans only the body root, so the keys a litellm_params_template merged in get the auth stage's scan here
fn template_refusal(parts: &Parts, data: &JsonMap) -> Option<Response> {
    let server = parts.extensions.get::<Arc<ServerState>>()?;
    let Ok(merged) = serde_json::from_value::<JsonObject>(JsonValue::Object(data.clone())) else {
        // every JSON value fits the scan's object, so this branch only keeps the scan closed
        return Some(unreadable_body_response());
    };
    let refused = scan_object(&server.request_body_safety, &merged).err()?;
    Some(denial_response(&refused))
}

// everything the guarded part of a route reads once its data is built
struct Guarded<'call, K> {
    state: &'call AgentCollectionState<K>,
    context: &'call AuthContext,
    key: &'call K,
    parts: &'call Parts,
    operation: AgentOperation,
}

// the guard runs before the pre-call and the call, so its 401 never enters the exception mapping
async fn guarded<K>(call: Guarded<'_, K>, data: JsonMap) -> Response
where
    K: Send + Sync,
{
    let Guarded {
        state,
        context,
        key,
        parts,
        operation,
    } = call;
    if let Err(missing) = guards::enforce_provider_key(&data, &context.principal) {
        return missing.into_response();
    }
    let input = PreCallInput {
        data,
        request: parts,
        key,
        route_type: operation.route_type(),
        version: Some(state.version.as_str()),
        model: None,
        skip_guardrails: false,
    };
    let output = match state.pre_call.pre_call(input).await {
        Ok(output) => output,
        Err(error) => {
            return state
                .processing
                .handle_exception(LlmApiFailure::from(error.failure), &error.data, key)
                .await;
        }
    };
    processed(state, key, parts, operation, output).await
}

async fn processed<K>(
    state: &AgentCollectionState<K>,
    key: &K,
    parts: &Parts,
    operation: AgentOperation,
    output: PreCallOutput,
) -> Response
where
    K: Send + Sync,
{
    let PreCallOutput { data, logging } = output;
    let call = AgentCall {
        data: &data,
        logging,
        request: parts,
        key,
        operation,
        version: state.version.as_str(),
    };
    match state.processing.process(call).await {
        Ok(response) => response,
        Err(failure) => state.processing.handle_exception(failure, &data, key).await,
    }
}
