use std::sync::Arc;
use std::time::TryFromFloatSecsError;

use async_trait::async_trait;
use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{delete, post};
use axum::{Json, Router};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::core_settings::CoreSettings;
use betterlite_core::api::eval_create_list::DEFAULT_EVALS_PROVIDER;
use betterlite_core::api::eval_create_list::config::EvalsConfigs;
use betterlite_core::api::eval_get_update::error::EvalsGetUpdateFailureError;
use betterlite_core::api::eval_lifecycle::error::EvalLifecycleFailure;
use betterlite_core::api::request_body::{ParsedJson, RequestBodyError, parse_json_bytes};
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::evals::openai::OpenAiEvalsConfig;
use betterlite_openai::openai_base_config::Object;

use crate::api::agents::collection_routes::merge::query_values;
use crate::api::anthropic_messages_routes::key::{KeyError, MessagesKey};
use crate::api::eval_call_route::{EvalCallKind, EvalCallRoute, EvalRouteError};
use crate::api::response_tail::{header_cost, header_input, logging_view};
use crate::api::vector_file_routes::failure::detail_response;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::custom_headers::custom_headers;
use crate::error_body::unauthenticated;
use crate::mcp::oauth_routes::body_failure;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::key::PreCallKey as _;
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::state::ProxyLogging;
use crate::routes::with_request_timeout;
use crate::state::ServerState;

mod sdk;
mod tests;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, thiserror::Error)]
pub enum Failure {
    #[error(transparent)]
    PreCall(#[from] PreCallFailure),
    #[error(transparent)]
    Key(#[from] KeyError),
    #[error(transparent)]
    Route(#[from] EvalRouteError),
    #[error("invalid eval request field at {}", .0.path())]
    BadArguments(#[from] serde_path_to_error::Error<serde_json::Error>),
    #[error("invalid timeout")]
    Timeout(#[from] TryFromFloatSecsError),
    #[error(transparent)]
    Update(#[from] Box<EvalsGetUpdateFailureError>),
    #[error(transparent)]
    Lifecycle(#[from] Box<EvalLifecycleFailure>),
    #[error(transparent)]
    Logging(#[from] ResponseRewriteError),
}

pub struct FailureCall<'call> {
    pub key: &'call UserAPIKeyAuth,
    pub data: &'call mut Object,
    pub request: &'call Parts,
    pub version: &'call str,
    pub logging: Option<&'call mut LoggingState>,
    pub proxy_logging: &'call ProxyLogging,
}

#[async_trait]
pub trait EvalExceptions: Send + Sync {
    async fn handle_llm_api_exception(&self, failure: Failure, call: FailureCall<'_>) -> Response;
}

struct Services {
    server: Arc<ServerState>,
    configs: EvalsConfigs,
    core: CoreSettings,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    routing: Arc<EvalCallRoute>,
    exceptions: Arc<dyn EvalExceptions>,
}

#[derive(Clone, Copy)]
enum Mutation {
    Update,
    Delete,
    Cancel,
}

impl Mutation {
    const fn kind(self) -> EvalCallKind {
        match self {
            Self::Update => EvalCallKind::UpdateEval,
            Self::Delete => EvalCallKind::DeleteEval,
            Self::Cancel => EvalCallKind::CancelEval,
        }
    }
}

pub fn routes(
    server: &Arc<ServerState>,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    routing: Arc<EvalCallRoute>,
    exceptions: Arc<dyn EvalExceptions>,
) -> Router {
    let config = &server.config;
    let settings = &config.sections.resource_sdk_settings;
    let global = config.sections.routing_timeouts.global;
    let services = Arc::new(Services {
        configs: EvalsConfigs {
            openai: OpenAiEvalsConfig {
                api_key: settings.api_key.clone(),
                openai_key: settings.openai_key.clone(),
                env_api_key: settings.openai_api_key.clone(),
            },
        },
        core: CoreSettings {
            request_timeout_seconds: global.seconds,
            request_timeout_explicit: global.explicitly_set,
            litellm_request_timeout: config.litellm_settings.request_timeout,
            model_timeout_overrides: config
                .model_list
                .iter()
                .map(|entry| entry.litellm_params.timeout)
                .collect(),
        },
        server: Arc::clone(server),
        pre_call,
        routing,
        exceptions,
    });
    let update = post(handle).with_state((Arc::clone(&services), Mutation::Update));
    let remove = delete(handle).with_state((Arc::clone(&services), Mutation::Delete));
    let cancel = post(handle).with_state((services, Mutation::Cancel));
    let router = Router::new()
        .route("/v1/evals/{eval_id}", update.merge(remove))
        .route("/v1/evals/{eval_id}/cancel", cancel);
    with_request_timeout(router)
}

async fn handle(
    State((services, operation)): State<(Arc<Services>, Mutation)>,
    Path(eval_id): Path<String>,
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
    let mut data = match read_body(body, limit).await {
        Ok(bytes) if bytes.is_empty() => Object::new(),
        Ok(bytes) => match parse_json_bytes(&bytes) {
            ParsedJson::Object(fields) => fields.into_iter().collect(),
            ParsedJson::Invalid => return body_failure(&RequestBodyError::InvalidJson),
            ParsedJson::NotObject => return body_failure(&RequestBodyError::NotAnObject),
        },
        Err(BufferError::TooLarge { observed }) => return body_too_large_response(observed, limit),
        Err(BufferError::Unreadable(_source)) => return unreadable_body_response(),
    };
    // Only the deployment or server may choose where the SDK sends credentials.
    if data.contains_key("api_base") {
        return detail_response(400, "api_base is reserved for server configuration");
    }
    data.insert("eval_id".to_owned(), JsonValue::String(eval_id));
    let model = select(&mut data, &parts);
    let input = PreCallInput {
        data,
        key,
        request: &parts,
        model: model.as_deref(),
        route_type: operation.kind().route_type(),
        version: Some(VERSION),
        skip_guardrails: false,
    };
    services.process(operation, input).await
}

fn select(data: &mut Object, request: &Parts) -> Option<String> {
    let mut query = query_values(request.uri.query());
    data.entry("custom_llm_provider").or_insert_with(|| {
        JsonValue::String(
            query
                .remove("custom_llm_provider")
                .unwrap_or_else(|| DEFAULT_EVALS_PROVIDER.to_owned()),
        )
    });
    let current = data.get("model");
    let body = current.and_then(JsonValue::as_str);
    // Leave wrong types for the shared pre-call validator, even when a fallback exists.
    if current.is_some_and(|value| !value.is_null()) && body != Some("") {
        return body.map(str::to_owned);
    }
    let fallback = query
        .remove("model")
        .filter(|name| !name.is_empty())
        .or_else(|| {
            request
                .headers
                .get("x-litellm-model")?
                .to_str()
                .ok()
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        });
    if let Some(model) = fallback {
        data.insert("model".to_owned(), JsonValue::String(model.clone()));
        return Some(model);
    }
    body.map(str::to_owned)
}

impl Services {
    async fn process(
        &self,
        operation: Mutation,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Response {
        let key = input.key;
        let request = input.request;
        let (failure, mut data, mut logging) = match self.pre_call.pre_call(input).await {
            Err(error) => (Failure::PreCall(error.failure), error.data, None),
            Ok(mut admitted) => match Box::pin(self.execute(operation, key, &mut admitted)).await {
                Ok(response) => return response,
                Err(error) => (error, admitted.data, Some(admitted.logging)),
            },
        };
        self.exceptions
            .handle_llm_api_exception(
                failure,
                FailureCall {
                    key,
                    request,
                    data: &mut data,
                    version: VERSION,
                    logging: logging.as_mut(),
                    proxy_logging: &self.server.shared.proxy_logging,
                },
            )
            .await
    }

    async fn execute(
        &self,
        operation: Mutation,
        key: &UserAPIKeyAuth,
        admitted: &mut PreCallOutput,
    ) -> Result<Response, Failure> {
        let view = MessagesKey::new(key)?;
        // Keep the processor's copy for hooks, separate from the SDK's deployment credentials.
        let prepared =
            self.routing
                .prepare(operation.kind(), admitted.data.clone(), view.team_id())?;
        let body = self
            .invoke(operation, prepared, &mut admitted.logging)
            .await?;
        let (log, request) = logging_view(admitted)?;
        let hidden = Object::new();
        let mut input = header_input(
            view.headers,
            Some(&admitted.logging.litellm_call_id),
            &hidden,
            &request,
            header_cost(&hidden, &admitted.data),
        );
        input.logging = Some(log);
        input.version = Some(VERSION.to_owned());
        let headers = custom_headers(&input, self.server.config.sections.detailed_timing);
        Ok((headers, Json(body)).into_response())
    }
}
