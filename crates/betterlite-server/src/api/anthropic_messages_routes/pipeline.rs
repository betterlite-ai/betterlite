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
use crate::api::anthropic_messages_routes::state::{MessagesSettings, MessagesStreams};
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::success_logging::SuccessExit;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::first_byte_sse::{ProducedResponse, open_sse_before_first_byte};
use crate::keepalive_interval::{PingSetting, ttft_interval_for};
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting};
use crate::messages_call::{MessagesCallParts, MessagesCallSteps};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::router_views::RouterViews;
use crate::server::ServerError;
use crate::sse_error_frames::SseFailure;

mod answers;
pub(crate) mod failures;

use answers::{message_answer, stream_answer};
use failures::{CallFailed, call_failed, call_failure, fail};

const ROUTE_TYPE: &str = "anthropic_messages";
const MEDIA_TYPE: &str = "text/event-stream";
const REQUEST_ID_HEADER: &str = "x-request-id";
const CLIENT_MODEL_KEY: &str = "_litellm_client_requested_model";

// The route's half of base_process_llm_request: keepalive wrap, pre-call, call, and the two success tails
pub(crate) struct MessagesPipeline {
    pub(crate) pre_call: Arc<dyn PreCall<MessagesKey>>,
    pub(crate) streams: Arc<dyn MessagesStreams>,
    pub(crate) calls: MessagesCallParts,
    pub(crate) router_slot: Option<Arc<RouterViews>>,
    pub(crate) hooks: Arc<dyn MessagesHooks>,
    pub(crate) settings: Arc<MessagesSettings>,
    // built once with the route; a logging wiring that failed to start fails each request before its call
    pub(crate) success: Result<SuccessExit, ServerError>,
    // the wrapper's failure exit and the failure hook's logging object; None when its runtime did not build
    pub(crate) failure: Option<Arc<FailureExit>>,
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

// What respond reads before the keepalive wrap starts the call: the client's model name and the call steps over the routing it saw
struct RequestCall {
    client_model: Option<String>,
    steps: Arc<MessagesCallSteps>,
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
        let (routing, steps) = self.call_steps();
        let keepalive = self.settings.keepalive.as_ref();
        let interval = routing
            .as_deref()
            .map_or_else(
                || ttft_interval_for(None, &request_value, keepalive),
                |port| ttft_interval_for(Some(port), &request_value, keepalive),
            )
            .map(|duration| PingSetting::Seconds(duration.as_secs_f64()));
        let call = RequestCall {
            client_model,
            steps: Arc::new(steps),
        };
        let pipeline = Arc::clone(self);
        let produced = async move {
            Ok::<ProducedResponse, SseFailure>(
                Box::pin(pipeline.produce(parts, key, data, call)).await,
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
        call: RequestCall,
    ) -> ProducedResponse {
        let (request_parts, caller, prepared) = Arc::clone(&self)
            .run_pre_call(parts, key, request_data)
            .await;
        let output = match prepared {
            Ok(ready) => ready,
            Err(failure) => {
                return Box::pin(fail(self, caller, failure, None, request_parts)).await;
            }
        };
        let call_id = output.logging.litellm_call_id.clone();
        let (outcome, data, log) = match self
            .call(&caller, call.steps, output.data, output.logging)
            .await
        {
            Ok(answered) => answered,
            Err(failed) => {
                return Box::pin(call_failed(self, caller, failed, request_parts)).await;
            }
        };
        self.hooks.update_request_status(&call_id, "success");
        let base = AnswerInputs {
            data,
            hidden: JsonMap::new(),
            client_model: call.client_model,
            call_id,
            log,
        };
        match outcome {
            MessagesOutcome::Stream { source, hidden } => {
                let answer = AnswerInputs { hidden, ..base };
                Box::pin(stream_answer(self, caller, answer, source, request_parts)).await
            }
            MessagesOutcome::Message { body, hidden } => {
                let answer = AnswerInputs { hidden, ..base };
                Box::pin(message_answer(self, caller, body, answer, request_parts)).await
            }
        }
    }

    // _process_llm_request sets the deferral before the call, so the success exit is read before anything is sent
    async fn call(
        &self,
        caller: &MessagesKey,
        steps: Arc<MessagesCallSteps>,
        data: JsonMap,
        logging: LoggingState,
    ) -> Result<(MessagesOutcome, JsonMap, RequestLog), CallFailed> {
        let exit = self.success.as_ref().map_err(|error| CallFailed {
            failure: MessagesFailure {
                kind: FailureKind::Ordinary(Box::new(OrdinaryFailure {
                    status: 500_u16,
                    message: error.to_string(),
                    error_type: None,
                    param: None,
                    timeout: None,
                })),
                data: data.clone(),
            },
            logging: None,
            failed_at: None,
        })?;
        let state = Arc::new(Mutex::new(logging));
        let streaming = data.get("stream") == Some(&JsonValue::Bool(true));
        exit.defer_for_guardrails(&state, streaming).await;
        let (outcome, hooked) = run_call(
            Arc::clone(&self.hooks),
            steps,
            caller.clone(),
            data,
            Arc::clone(&state),
        )
        .await?;
        let log = RequestLog {
            exit: exit.clone(),
            state,
            answered_at: Utc::now().fixed_offset(),
        };
        Ok((outcome, hooked, log))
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

    // route_request reads llm_router on every call, so a router installed after startup reaches the next request
    fn call_steps(&self) -> (Option<Arc<dyn MessagesRouting>>, MessagesCallSteps) {
        let installed = self
            .router_slot
            .as_ref()
            .is_none_or(|views| views.current().is_some());
        let routing = if installed {
            self.calls.routing.clone()
        } else {
            None
        };
        let parts = MessagesCallParts {
            dispatch: Arc::clone(&self.calls.dispatch),
            routing: routing.clone(),
            read_through: self.calls.read_through.clone(),
            mock: self.calls.mock,
            user_model: self.calls.user_model.clone(),
        };
        (routing, MessagesCallSteps::new(ROUTE_TYPE, parts))
    }
}

// LiteLLM's gather(next(during), next(route_request)) over self.data: the first failure cancels the other, and what the hook writes stays on the data. Only the call side holds the request's state.
async fn run_call(
    hooks: Arc<dyn MessagesHooks>,
    calls: Arc<MessagesCallSteps>,
    key: MessagesKey,
    data: JsonMap,
    logging: Arc<Mutex<LoggingState>>,
) -> Result<(MessagesOutcome, JsonMap), CallFailed> {
    let is_proxy_admin = key.is_proxy_admin;
    let mut during_data = data.clone();
    let hook_state = Arc::clone(&logging);
    let during = async move {
        let hooked = hooks
            .during_call_hook(DuringCall {
                key: &key,
                data: &mut during_data,
                route_type: ROUTE_TYPE,
            })
            .await;
        match hooked {
            Ok(()) => Ok(during_data),
            Err(error) => Err(CallFailed {
                failure: MessagesFailure {
                    kind: FailureKind::from(error),
                    data: during_data,
                },
                logging: Some(hook_state),
                failed_at: None,
            }),
        }
    };
    let call = async move {
        let called = calls
            .call(data.clone(), is_proxy_admin, Some(&logging))
            .await;
        called.map_err(|error| call_failure(error, data, logging))
    };
    let (hooked, outcome) = try_join(Box::pin(during), Box::pin(call)).await?;
    Ok((outcome, hooked))
}
