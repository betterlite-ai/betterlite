use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, request::Parts};
use axum::response::Response;
use axum::routing::{delete, get, post};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::eval_run_lifecycle::DEFAULT_PROVIDER;
use betterlite_core::api::eval_run_lifecycle::error::{EvalRunFailure, RunAction};
use betterlite_core::api::request_body::{ParsedJson, RequestBodyError, parse_json_bytes};
use betterlite_openai::evals::openai::OpenAiEvalsConfig;
use betterlite_openai::openai_base_config::Object;

use crate::api::agents::collection_routes::merge::query_values;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::eval_call_route::{EvalCallKind, EvalCallRoute};
use crate::api::eval_mutation_routes::{Failure, FailureCall};
use crate::api::response_tail::{header_cost, header_input, logging_view};
use crate::api::vector_file_routes::failure::detail_response;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::custom_headers::custom_headers;
use crate::error_body::unauthenticated;
use crate::mcp::oauth_routes::body_failure;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::routes::with_request_timeout;
use crate::state::ServerState;

mod sdk;
mod tests;

pub(crate) const RUN_PATH: &str = "/v1/evals/{eval_id}/runs/{run_id}";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const PROVIDER: &str = "custom_llm_provider";

pub type RunBodyError = RequestBodyError;

pub fn decode_run_body(bytes: &[u8]) -> Result<Object, RunBodyError> {
    match parse_json_bytes(bytes) {
        ParsedJson::Object(fields) => Ok(fields.into_iter().collect()),
        ParsedJson::NotObject => Err(RunBodyError::NotAnObject),
        ParsedJson::Invalid => Err(RunBodyError::InvalidJson),
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RunFailure {
    #[error(transparent)]
    Common(Box<Failure>),
    #[error(transparent)]
    Operation(#[from] Box<EvalRunFailure>),
}

impl From<Failure> for RunFailure {
    fn from(error: Failure) -> Self {
        Self::Common(Box::new(error))
    }
}

pub struct RunLifecycleState {
    server: Arc<ServerState>,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    routing: Arc<EvalCallRoute>,
    config: OpenAiEvalsConfig,
}

impl From<RunAction> for EvalCallKind {
    fn from(action: RunAction) -> Self {
        match action {
            RunAction::Get => Self::GetRun,
            RunAction::Cancel => Self::CancelRun,
            RunAction::Delete => Self::DeleteRun,
        }
    }
}

pub fn routes(state: RunLifecycleState) -> Router {
    let shared = Arc::new(state);
    let read = get(handle).with_state((Arc::clone(&shared), RunAction::Get));
    let cancel = post(handle).with_state((Arc::clone(&shared), RunAction::Cancel));
    let remove = delete(handle).with_state((shared, RunAction::Delete));
    // Axum would otherwise dispatch HEAD to the GET handler and bill an upstream call.
    let unsupported = || async {
        // Starlette advertises only the first matching route's method.
        (
            [(header::ALLOW, "GET")],
            detail_response(405, "Method Not Allowed"),
        )
    };
    let methods = read
        .merge(cancel)
        .merge(remove)
        .head(unsupported)
        .fallback(unsupported);
    with_request_timeout(Router::new().route(RUN_PATH, methods))
}

async fn handle(
    State((state, action)): State<(Arc<RunLifecycleState>, RunAction)>,
    Path((eval_id, run_id)): Path<(String, String)>,
    request: Request,
) -> Response {
    let limit = max_body_bytes(&request);
    let (parts, body) = request.into_parts();
    let Some(key) = parts
        .extensions
        .get::<AuthContext>()
        .and_then(|context| context.principal.source_key.0.as_ref())
    else {
        return unauthenticated();
    };
    let mut data = match action {
        RunAction::Get => Object::new(),
        RunAction::Cancel | RunAction::Delete => match optional_body(body, limit).await {
            Ok(fields) => fields,
            Err(response) => return *response,
        },
    };
    data.insert("eval_id".to_owned(), JsonValue::String(eval_id));
    data.insert("run_id".to_owned(), JsonValue::String(run_id));
    select_route(&parts, action, &mut data);
    let model = data
        .get("model")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let input = PreCallInput {
        data,
        request: &parts,
        key,
        route_type: EvalCallKind::from(action).route_type(),
        version: Some(VERSION),
        model: model.as_deref(),
        skip_guardrails: false,
    };
    Box::pin(state.process(action, input)).await
}

async fn optional_body(body: Body, limit: usize) -> Result<Object, Box<Response>> {
    let bytes = match read_body(body, limit).await {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => {
            return Err(Box::new(body_too_large_response(observed, limit)));
        }
        Err(BufferError::Unreadable(_source)) => return Err(Box::new(unreadable_body_response())),
    };
    if bytes.is_empty() {
        return Ok(Object::new());
    }
    let data = decode_run_body(&bytes).map_err(|error| Box::new(body_failure(&error)))?;
    // Only the deployment may set the destination for the server's credentials.
    if data.contains_key("api_base") {
        return Err(Box::new(detail_response(
            400,
            "api_base is reserved for server configuration",
        )));
    }
    Ok(data)
}

fn select_route(parts: &Parts, action: RunAction, data: &mut Object) {
    let query = query_values(parts.uri.query());
    data.entry(PROVIDER).or_insert_with(|| {
        JsonValue::from(query.get(PROVIDER).map_or(DEFAULT_PROVIDER, String::as_str))
    });
    let header = parts
        .headers
        .get("x-litellm-model")
        .and_then(|value| value.to_str().ok())
        .filter(|name| !name.is_empty());
    let parameter = query
        .get("model")
        .map(String::as_str)
        .filter(|name| !name.is_empty());
    let selected = match action {
        RunAction::Get => header.or(parameter),
        RunAction::Cancel | RunAction::Delete => match data.get("model") {
            None | Some(JsonValue::Null) => parameter.or(header),
            Some(JsonValue::String(name)) if name.is_empty() => parameter.or(header),
            // Preserve explicit values, including wrong types for pre-call validation.
            Some(_) => None,
        },
    };
    if let Some(name) = selected {
        data.insert("model".to_owned(), JsonValue::from(name));
    }
}

impl RunLifecycleState {
    #[must_use]
    pub fn new(
        server: &Arc<ServerState>,
        step: Arc<dyn PreCall<UserAPIKeyAuth>>,
        routing: Arc<EvalCallRoute>,
    ) -> Self {
        let settings = &server.config.sections.resource_sdk_settings;
        let config = OpenAiEvalsConfig {
            api_key: settings.api_key.clone(),
            openai_key: settings.openai_key.clone(),
            env_api_key: settings.openai_api_key.clone(),
        };
        Self {
            server: Arc::clone(server),
            step,
            routing,
            config,
        }
    }

    async fn process(
        &self,
        action: RunAction,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Response {
        let request = input.request;
        let key = input.key;
        let client_model = input.model;
        let (failure, mut data, mut logging) = match self.step.pre_call(input).await {
            Err(error) => (
                RunFailure::from(Failure::PreCall(error.failure)),
                error.data,
                None,
            ),
            Ok(mut prepared) => {
                match Box::pin(self.execute(action, key, client_model, &mut prepared)).await {
                    Ok(response) => return response,
                    Err(error) => (error, prepared.data, Some(prepared.logging)),
                }
            }
        };
        let call = FailureCall {
            key,
            data: &mut data,
            request,
            version: VERSION,
            logging: logging.as_mut(),
            proxy_logging: &self.server.shared.proxy_logging,
        };
        failure.respond(&self.server, call).await
    }

    async fn execute(
        &self,
        action: RunAction,
        key: &UserAPIKeyAuth,
        client_model: Option<&str>,
        prepared: &mut PreCallOutput,
    ) -> Result<Response, RunFailure> {
        // Deployment credentials must stay out of the copy retained for failure hooks.
        let fields = self
            .routing
            .prepare(
                EvalCallKind::from(action),
                prepared.data.clone(),
                team_id(key),
            )
            .map_err(Failure::from)?;
        let mut response =
            Box::pin(sdk::invoke(self, action, fields, prepared, client_model)).await?;
        let (logging, request) = logging_view(prepared).map_err(Failure::from)?;
        let hidden = Object::new();
        let cost = header_cost(&hidden, &prepared.data);
        let view = MessagesKey::new(key).map_err(Failure::from)?;
        let id = &prepared.logging.litellm_call_id;
        let mut input = header_input(view.headers, Some(id), &hidden, &request, cost);
        input.version = Some(VERSION.to_owned());
        input.logging = Some(logging);
        let timing = self.server.config.sections.detailed_timing;
        response
            .headers_mut()
            .extend(custom_headers(&input, timing));
        Ok(response)
    }
}
