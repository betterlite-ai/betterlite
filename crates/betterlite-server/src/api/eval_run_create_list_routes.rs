use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{Method, request::Parts};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::{ParsedJson, RequestBodyError, parse_json_bytes};
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::error::RedactionError;

use self::reply::Failure;
use crate::api::agents::collection_routes::merge::query_values;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::eval_call_route::{EvalCallKind, EvalCallRoute};
use crate::api::vector_file_routes::failure::internal_error;
use crate::api::vector_management_read::caller::CallerView;
use crate::api::vector_management_read::query::QueryError;
use crate::api::vector_store_routes::validate_destination;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::error_body::unauthenticated;
use crate::mcp::oauth_routes::body_failure;
use crate::pre_call::key::PreCallKey as _;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::state::ServerState;

mod reply;
mod sdk;
mod tests;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const PROVIDER: &str = "custom_llm_provider";

#[derive(Clone, Copy)]
enum Operation {
    Create,
    List,
}

impl From<Operation> for EvalCallKind {
    fn from(operation: Operation) -> Self {
        match operation {
            Operation::Create => Self::CreateRun,
            Operation::List => Self::ListRuns,
        }
    }
}

struct Routes {
    server: Arc<ServerState>,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    calls: Arc<EvalCallRoute>,
    service: Result<sdk::Service, RedactionError>,
}

pub fn routes(
    server: &Arc<ServerState>,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    calls: Arc<EvalCallRoute>,
) -> Router {
    let state = Routes {
        server: Arc::clone(server),
        pre_call,
        calls,
        service: sdk::service(server),
    };
    Router::new()
        .route("/v1/evals/{eval_id}/runs", get(handle).post(handle))
        .with_state(Arc::new(state))
}

async fn handle(
    State(state): State<Arc<Routes>>,
    Path(eval_id): Path<String>,
    request: Request,
) -> Response {
    let limit = max_body_bytes(&request);
    let (parts, body) = request.into_parts();
    let key = match caller(&parts) {
        Ok(key) => key,
        Err(response) => return *response,
    };
    let query = query_values(parts.uri.query());
    let (kind, mut data) = if parts.method == Method::POST {
        match create_data(body, limit).await {
            Ok(data) => (Operation::Create, data),
            Err(response) => return *response,
        }
    } else {
        match list_data(&query) {
            Ok(data) => (Operation::List, data),
            Err(error) => return error.into_response(),
        }
    };
    data.insert("eval_id".to_owned(), JsonValue::String(eval_id));
    let model = routing_fields(&parts, &query, &mut data);
    let Ok(view) = MessagesKey::new(&key) else {
        return internal_error();
    };
    let call = Call {
        state: &state,
        parts: &parts,
        key: &key,
        view,
    };
    Box::pin(process(&call, kind, data, model.as_deref())).await
}

fn caller(parts: &Parts) -> Result<UserAPIKeyAuth, Box<Response>> {
    if let Some(auth) = parts.extensions.get::<UserAPIKeyAuth>() {
        return Ok(auth.clone());
    }
    let Some(context) = parts.extensions.get::<AuthContext>() else {
        return Err(Box::new(unauthenticated()));
    };
    CallerView::from_principal(&context.principal)
        .map(|caller| caller.key)
        .map_err(|error| Box::new(error.into_response()))
}

async fn create_data(body: Body, limit: usize) -> Result<Object, Box<Response>> {
    let bytes = read_body(body, limit).await.map_err(|error| {
        Box::new(match error {
            BufferError::TooLarge { observed } => body_too_large_response(observed, limit),
            BufferError::Unreadable(_source) => unreadable_body_response(),
        })
    })?;
    if bytes.is_empty() {
        return Ok(Object::new());
    }
    let data = match parse_json_bytes(&bytes) {
        ParsedJson::Object(fields) => fields.into_iter().collect(),
        ParsedJson::NotObject => {
            return Err(Box::new(body_failure(&RequestBodyError::NotAnObject)));
        }
        ParsedJson::Invalid => return Err(Box::new(body_failure(&RequestBodyError::InvalidJson))),
    };
    validate_destination(&data)?;
    Ok(data)
}

fn list_data(query: &BTreeMap<String, String>) -> Result<Object, QueryError> {
    let limit = query.get("limit").map_or(Ok(20_i64), |raw| {
        raw.parse::<i64>()
            .map_err(|source| QueryError::NotAnInteger {
                name: "limit",
                source,
            })
    })?;
    let mut data = Object::new();
    data.insert("limit".to_owned(), JsonValue::from(limit));
    for field in ["after", "before", "order"] {
        data.insert(field.to_owned(), JsonValue::from(query.get(field).cloned()));
    }
    Ok(data)
}

fn routing_fields(
    parts: &Parts,
    query: &BTreeMap<String, String>,
    data: &mut Object,
) -> Option<String> {
    data.entry(PROVIDER)
        .or_insert_with(|| JsonValue::from(query.get(PROVIDER).map_or("openai", String::as_str)));
    let selected = parts
        .headers
        .get("x-litellm-model")
        .and_then(|value| value.to_str().ok())
        .or_else(|| query.get("model").map(String::as_str))
        .map(JsonValue::from)
        .or_else(|| data.get("model").filter(|value| !value.is_null()).cloned())
        .or_else(|| {
            data.get("completion")?
                .as_object()?
                .get("model")
                .filter(|value| !value.is_null())
                .cloned()
        });
    if let Some(model) = selected {
        data.insert("model".to_owned(), model);
    }
    data.get("model")
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

struct Call<'request> {
    state: &'request Routes,
    parts: &'request Parts,
    key: &'request UserAPIKeyAuth,
    view: MessagesKey,
}

async fn process(call: &Call<'_>, kind: Operation, data: Object, model: Option<&str>) -> Response {
    let client_model = call
        .parts
        .extensions
        .get::<Markers>()
        .and_then(|markers| markers.client_model.as_deref())
        .or(model);
    let input = PreCallInput {
        data,
        request: call.parts,
        key: call.key,
        route_type: EvalCallKind::from(kind).route_type(),
        version: Some(VERSION),
        model,
        skip_guardrails: false,
    };
    let mut prepared = match call.state.pre_call.pre_call(input).await {
        Ok(output) => output,
        Err(error) => {
            return call.failure(Failure::from(error.failure), error.data).await;
        }
    };
    match invoke(call, kind, &mut prepared).await {
        Ok(answer) => call.success(&prepared, answer, client_model),
        Err(error) => call.failure(error, prepared.data).await,
    }
}

async fn invoke(
    call: &Call<'_>,
    kind: Operation,
    prepared: &mut PreCallOutput,
) -> Result<sdk::Answer, Failure> {
    let service = call
        .state
        .service
        .as_ref()
        .map_err(|error| Failure::Redaction(error.clone()))?;
    // Keep the pre-call data for proxy hooks, apart from the deployment's credentials.
    let fields = call.state.calls.prepare(
        EvalCallKind::from(kind),
        prepared.data.clone(),
        call.view.team_id(),
    )?;
    Box::pin(sdk::execute(
        service,
        kind,
        fields,
        &mut prepared.logging,
        &call.state.server,
    ))
    .await
}
