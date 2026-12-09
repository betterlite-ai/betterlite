use axum::Json as AxumJson;
use axum::body::to_bytes;
use axum::extract::{Extension, Path, Request, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::routes::CallType;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::{denial_response, unauthenticated};
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_management::management_effects::wrapper::default_management_auth;
use serde::Deserialize;

use super::errors::{
    CallerFieldsError, SearchAuthError, exception_from_hook, exception_with, unhandled_internal,
};
use super::ports::{DispatchCall, PreCallCall, PrepareCall, SearchCallState};

const REQUEST_BODY_LIMIT: usize = TransportLimits::DEFAULT.body_bytes;
const SEARCH_TOOL_NAME: &str = "search_tool_name";
const MODEL: &str = "model";
const METADATA: &str = "metadata";
const MODEL_GROUP: &str = "model_group";
const CUSTOM_LLM_PROVIDER: &str = "custom_llm_provider";
const TEAM_METADATA_KEY: &str = "user_api_key_team_metadata";
const TEAM_ID_KEY: &str = "user_api_key_team_id";
// Starlette matches a POST to a list path against the path-parameter route, so the name is its last segment
const TOOLS_PATH_NAME: &str = "tools";
const TOOLS_PATH_SUFFIX: &str = "/tools";
const ROUTE_TYPE: CallType = CallType::Asearch;

// every POST path, all one handler: the tool name comes from the path only where the route has one
pub(super) async fn search(
    State(state): State<SearchCallState>,
    search_tool_name: Option<Path<String>>,
    caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Response {
    let path_name = search_tool_name
        .map(|Path(name)| name)
        .or_else(|| tools_path_name(request.uri().path()));
    Box::pin(search_with(state, caller, request, path_name)).await
}

// a POST to /v1/search/tools or /search/tools reaches the list route, whose last segment names the tool as Starlette's match would
fn tools_path_name(path: &str) -> Option<String> {
    if path.ends_with(TOOLS_PATH_SUFFIX) {
        return Some(TOOLS_PATH_NAME.to_owned());
    }
    None
}

// the key must be there before the body is read, as the auth dependency runs before LiteLLM's handler
async fn search_with(
    state: SearchCallState,
    caller: Option<Extension<AuthContext>>,
    request: Request,
    path_name: Option<String>,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let (parts, body) = request.into_parts();
    let Ok(raw) = to_bytes(body, REQUEST_BODY_LIMIT).await else {
        return unhandled_internal();
    };
    search_request(&state, &context, path_name, &parts, &raw).await
}

async fn search_request(
    state: &SearchCallState,
    context: &AuthContext,
    path_name: Option<String>,
    parts: &Parts,
    body: &[u8],
) -> Response {
    let key = match default_management_auth(context.principal.source_key.0.as_ref()) {
        Ok(key) => key,
        Err(error) => {
            tracing::error!(%error, "the caller's key could not be built");
            return unhandled_internal();
        }
    };
    let fields: CallerFields = match serde_json::to_value(&key)
        .map_err(CallerFieldsError::Json)
        .and_then(|encoded| serde_json::from_value(encoded).map_err(CallerFieldsError::Json))
    {
        Ok(fields) => fields,
        Err(error) => {
            tracing::error!(%error, "the caller's team fields could not be read");
            return unhandled_internal();
        }
    };
    let Some(mut data) = parse_body(body) else {
        return unhandled_internal();
    };
    if let Err(response) = edit_body(state, &key, &fields, path_name, &mut data).await {
        return *response;
    }
    apply_team_metadata(&mut data, fields);
    run_pipeline(state, &key, parts, data).await
}

// (1) and (2): the path wins over the body, and a non-empty name runs the model edit, the checks and the tool match
async fn edit_body(
    state: &SearchCallState,
    key: &UserAPIKeyAuth,
    fields: &CallerFields,
    path_name: Option<String>,
    data: &mut JsonObject,
) -> Result<(), Box<Response>> {
    if let Some(name) = path_name {
        data.insert(SEARCH_TOOL_NAME.to_owned(), Json::Text(name));
    }
    let Some(tool_name) = body_tool_name(data) else {
        return Ok(());
    };
    data.insert(MODEL.to_owned(), Json::Text(tool_name.clone()));
    if let Err(error) = authorize(state, key, fields.team_id.as_deref(), &tool_name).await {
        tracing::error!("Search tool authorization failed for {tool_name}: {error}");
        return Err(Box::new(error.answer()));
    }
    apply_matching_tool(state, data, &tool_name).map_err(|()| Box::new(unhandled_internal()))
}

// (2) a JSON tool name that is not a non-empty string counts as no name, as LiteLLM's truthiness check does
fn body_tool_name(data: &JsonObject) -> Option<String> {
    match data.get(SEARCH_TOOL_NAME) {
        Some(Json::Text(name)) if !name.is_empty() => Some(name.clone()),
        None | Some(_) => None,
    }
}

// the key check first, then the team's only when the key names a team
async fn authorize(
    state: &SearchCallState,
    key: &UserAPIKeyAuth,
    team_id: Option<&str>,
    tool_name: &str,
) -> Result<(), SearchAuthError> {
    if let Err(denial) = state.checks.can_key_call_search_tool(tool_name, key) {
        return Err(SearchAuthError::Denial(denial));
    }
    let Some(team_id_value) = team_id.filter(|candidate| !candidate.is_empty()) else {
        return Ok(());
    };
    let team = state.teams.team_object(team_id_value).await?;
    if let Err(denial) = state
        .checks
        .can_team_call_search_tool(tool_name, Some(&team.team))
    {
        return Err(SearchAuthError::Denial(denial));
    }
    Ok(())
}

// the first router tool with this name: its provider, then the name as the metadata's model group
fn apply_matching_tool(
    state: &SearchCallState,
    data: &mut JsonObject,
    tool_name: &str,
) -> Result<(), ()> {
    let entries = state.source.entries().map_err(|error| {
        tracing::error!("the router's search tools could not be read: {error}");
    })?;
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.search_tool_name.as_deref() == Some(tool_name))
    else {
        return Ok(());
    };
    if let Some(provider) = entry
        .litellm_params
        .search_provider
        .as_deref()
        .filter(|provider| !provider.is_empty())
    {
        data.insert(
            CUSTOM_LLM_PROVIDER.to_owned(),
            Json::Text(provider.to_owned()),
        );
    }
    if !data.contains_key(METADATA) {
        data.insert(METADATA.to_owned(), Json::Object(JsonObject::new()));
    }
    match data.get_mut(METADATA) {
        Some(Json::Object(metadata)) => {
            metadata.insert(MODEL_GROUP.to_owned(), Json::Text(tool_name.to_owned()));
            Ok(())
        }
        None | Some(_) => Err(()),
    }
}

// (3) metadata is an object from here on, and the caller's team fields join it only when they are set
fn apply_team_metadata(data: &mut JsonObject, fields: CallerFields) {
    if !matches!(data.get(METADATA), Some(Json::Object(_))) {
        data.insert(METADATA.to_owned(), Json::Object(JsonObject::new()));
    }
    let Some(Json::Object(metadata)) = data.get_mut(METADATA) else {
        return;
    };
    if let Some(team_metadata) = fields.team_metadata {
        metadata.insert(TEAM_METADATA_KEY.to_owned(), team_metadata);
    }
    if let Some(team_id) = fields.team_id {
        metadata.insert(TEAM_ID_KEY.to_owned(), Json::Text(team_id));
    }
}

// (4) preparation, pre-call and the asearch dispatch
async fn run_pipeline(
    state: &SearchCallState,
    key: &UserAPIKeyAuth,
    parts: &Parts,
    mut data: JsonObject,
) -> Response {
    let outcome: Result<Json, ProxyHookError> = async {
        state
            .pipeline
            .prepare(PrepareCall {
                key,
                data: &mut data,
                request: parts,
            })
            .await?;
        state
            .pipeline
            .pre_call(PreCallCall {
                key,
                data: &mut data,
                route_type: ROUTE_TYPE,
            })
            .await?;
        state
            .pipeline
            .dispatch(DispatchCall {
                key,
                data: &data,
                route_type: ROUTE_TYPE,
            })
            .await
    }
    .await;
    match outcome {
        Ok(body) => (StatusCode::OK, AxumJson(body)).into_response(),
        Err(error) => failure_answer(state, key, &mut data, &error).await,
    }
}

// a failure runs the failure hook, and a hook replacement becomes the answer
async fn failure_answer(
    state: &SearchCallState,
    key: &UserAPIKeyAuth,
    data: &mut JsonObject,
    error: &ProxyHookError,
) -> Response {
    let transformed = state
        .pipeline
        .post_call_failure_hook(key, data, error)
        .await;
    let exception = match transformed {
        Some(exception) => exception_with(exception.status, exception.detail),
        None => exception_from_hook(error),
    };
    denial_response(&exception)
}

fn parse_body(body: &[u8]) -> Option<JsonObject> {
    match serde_json::from_slice::<Json>(body) {
        Ok(Json::Object(data)) => Some(data),
        Ok(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | Err(_) => None,
    }
}

// the UserAPIKeyAuth fields this route reads; LiteLLM reads team_id and team_metadata off the token object
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CallerFields {
    team_id: Option<String>,
    team_metadata: Option<Json>,
}
