use std::sync::{Arc, Mutex};

use axum::http::request::Parts;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset, Utc};
use futures_util::future::try_join;

use crate::api::anthropic_messages_routes::errors::answer::sse_wrap_failure;
use crate::api::anthropic_messages_routes::errors::{
    FailureKind, MessagesFailure, OrdinaryFailure,
};
use crate::api::anthropic_messages_routes::hooks::{DuringCall, MessagesHooks};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::anthropic_messages_routes::state::MessagesSettings;
use crate::app::inference::success_logging::SuccessExit;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::first_byte_sse::{ProducedResponse, open_sse_before_first_byte};
use crate::keepalive_interval::{PingSetting, ttft_interval_for};
use crate::messages_call::MessagesCallSteps;
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::server::ServerError;
use crate::shared_stream::generator::SharedStreamGenerator;
use crate::shared_stream::passthrough::PassThroughHooks;
use crate::sse_error_frames::SseFailure;

mod answers;
pub(crate) mod failures;

use answers::{message_answer, stream_answer};
use failures::fail;

const ROUTE_TYPE: &str = "anthropic_messages";
const MEDIA_TYPE: &str = "text/event-stream";
const REQUEST_ID_HEADER: &str = "x-request-id";
const CLIENT_MODEL_KEY: &str = "_litellm_client_requested_model";

// The route's half of base_process_llm_request: keepalive wrap, pre-call, call, and the two success tails
pub(crate) struct MessagesPipeline {
    pub(crate) pre_call: Arc<dyn PreCall<MessagesKey>>,
    pub(crate) generator: SharedStreamGenerator<MessagesKey, PassThroughHooks>,
    pub(crate) calls: Arc<MessagesCallSteps>,
    pub(crate) routing: Option<Arc<dyn MessagesRouting>>,
    pub(crate) hooks: Arc<dyn MessagesHooks>,
    pub(crate) settings: Arc<MessagesSettings>,
    // built once with the route; a logging wiring that failed to start fails each request before its call
    pub(crate) success: Result<SuccessExit, ServerError>,
}

// the request's own logging state, the exit its success reaches and the instant its call answered
struct RequestLog {
    exit: SuccessExit,
    state: Arc<Mutex<LoggingState>>,
    answered_at: DateTime<FixedOffset>,
}

// Everything a success tail reads once the call produced an outcome
struct AnswerInputs {
    data: JsonMap,
    hidden: JsonMap,
    client_model: Option<String>,
    call_id: String,
    log: RequestLog,
}

impl MessagesPipeline {
    pub(crate) async fn respond(
        self: &Arc<Self>,
        parts: Parts,
        key: MessagesKey,
        data: JsonMap,
    ) -> Response {
        let client_model = parts
            .extensions
            .get::<Markers>()
            .and_then(|markers| markers.client_model.clone())
            .or_else(|| {
                data.get("model")
                    .and_then(JsonValue::as_str)
                    .map(str::to_owned)
            });
        let request_value = JsonValue::Object(data.clone());
        let routing_port = self.routing.as_deref();
        let keepalive = self.settings.keepalive.as_ref();
        let interval = routing_port
            .map_or_else(
                || ttft_interval_for(None, &request_value, keepalive),
                |port| ttft_interval_for(Some(port), &request_value, keepalive),
            )
            .map(|duration| PingSetting::Seconds(duration.as_secs_f64()));
        let pipeline = Arc::clone(self);
        let produced = async move {
            Ok::<ProducedResponse, SseFailure>(
                pipeline.produce(parts, key, data, client_model).await,
            )
        };
        match open_sse_before_first_byte(Box::pin(produced), interval, MEDIA_TYPE, None).await {
            Ok(response) => response,
            Err(failure) => sse_wrap_failure(&failure),
        }
    }

    async fn produce(
        self: Arc<Self>,
        parts: Parts,
        key: MessagesKey,
        request_data: JsonMap,
        client_model: Option<String>,
    ) -> ProducedResponse {
        let (request_parts, caller, prepared) = Arc::clone(&self)
            .run_pre_call(parts, key, request_data)
            .await;
        let output = match prepared {
            Ok(ready) => ready,
            Err(failure) => return fail(self, caller, failure, request_parts).await,
        };
        let call_id = output.logging.litellm_call_id.clone();
        let data = output.data;
        let (outcome, log) = match self.call(&caller, &data, output.logging).await {
            Ok(answered) => answered,
            Err(failure) => return fail(self, caller, failure, request_parts).await,
        };
        self.hooks.update_request_status(&call_id, "success");
        let base = AnswerInputs {
            data,
            hidden: JsonMap::new(),
            client_model,
            call_id,
            log,
        };
        match outcome {
            MessagesOutcome::Stream { source, hidden } => {
                let answer = AnswerInputs { hidden, ..base };
                stream_answer(self, caller, answer, source, request_parts).await
            }
            MessagesOutcome::Message { body, hidden } => {
                let answer = AnswerInputs { hidden, ..base };
                message_answer(self, caller, body, answer, request_parts).await
            }
        }
    }

    // _process_llm_request sets the deferral before the call, so the success exit is read before anything is sent
    async fn call(
        &self,
        caller: &MessagesKey,
        data: &JsonMap,
        logging: LoggingState,
    ) -> Result<(MessagesOutcome, RequestLog), MessagesFailure> {
        let exit = self.success.as_ref().map_err(|error| MessagesFailure {
            kind: FailureKind::Ordinary(Box::new(OrdinaryFailure {
                status: 500_u16,
                message: error.to_string(),
                error_type: None,
                param: None,
                timeout: None,
            })),
            data: data.clone(),
        })?;
        let state = Arc::new(Mutex::new(logging));
        let streaming = data.get("stream") == Some(&JsonValue::Bool(true));
        exit.defer_for_guardrails(&state, streaming).await;
        let outcome = run_call(
            Arc::clone(&self.hooks),
            Arc::clone(&self.calls),
            caller.clone(),
            data.clone(),
            Arc::clone(&state),
        )
        .await?;
        let log = RequestLog {
            exit: exit.clone(),
            state,
            answered_at: Utc::now().fixed_offset(),
        };
        Ok((outcome, log))
    }

    async fn run_pre_call(
        self: Arc<Self>,
        parts: Parts,
        key: MessagesKey,
        data: JsonMap,
    ) -> (Parts, MessagesKey, Result<PreCallOutput, MessagesFailure>) {
        let input = PreCallInput {
            data,
            request: &parts,
            key: &key,
            route_type: RouteType::AnthropicMessages,
            version: Some(self.settings.version.as_str()),
            model: None,
            skip_guardrails: false,
        };
        let output = self
            .pre_call
            .pre_call(input)
            .await
            .map_err(MessagesFailure::from_pre_call);
        (parts, key, output)
    }
}

// LiteLLM's gather(next(during), next(route_request)): the first failure cancels the other. Only the call side holds the request's state.
async fn run_call(
    hooks: Arc<dyn MessagesHooks>,
    calls: Arc<MessagesCallSteps>,
    key: MessagesKey,
    data: JsonMap,
    logging: Arc<Mutex<LoggingState>>,
) -> Result<MessagesOutcome, MessagesFailure> {
    let is_proxy_admin = key.is_proxy_admin;
    let during_data = data.clone();
    let during = async move {
        hooks
            .during_call_hook(DuringCall {
                key: &key,
                data: &during_data,
                route_type: ROUTE_TYPE,
            })
            .await
            .map_err(|error| MessagesFailure {
                kind: FailureKind::from(error),
                data: during_data,
            })
    };
    let call = async move {
        calls
            .call(data.clone(), is_proxy_admin, Some(&logging))
            .await
            .map_err(|error| MessagesFailure::from_call(error, data))
    };
    let ((), outcome) = try_join(Box::pin(during), Box::pin(call)).await?;
    Ok(outcome)
}
