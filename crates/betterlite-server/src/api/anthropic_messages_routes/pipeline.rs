use std::sync::{Arc, Mutex, PoisonError};

use axum::http::request::Parts;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_tokenizer::count::Counter;
use chrono::{DateTime, FixedOffset};
use futures_util::future::try_join;
use opentelemetry::{Context, context::FutureExt as _};

use crate::api::anthropic_messages_routes::errors::answer::sse_wrap_failure;
use crate::api::anthropic_messages_routes::errors::{FailureKind, MessagesFailure};
use crate::api::anthropic_messages_routes::hooks::{DuringCall, MessagesHooks};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::anthropic_messages_routes::state::{MessagesSettings, MessagesStreams};
use crate::app::agents::services::AgentServices;
use crate::app::inference::gateway_compaction::GatewayCompaction;
use crate::app::inference::router_routing::user_config::user_config_router;
use crate::app::inference::success_logging::SuccessExit;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::first_byte_sse::{ProducedResponse, open_sse_before_first_byte};
use crate::keepalive_interval::{PingSetting, ttft_interval_for};
use crate::messages_call::agents::AgentRoute;
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting};
use crate::messages_call::{MessagesCallParts, MessagesCallSteps};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::pre_call_step::step::HookLog;
use crate::router_views::RouterViews;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::sse_error_frames::SseFailure;
use crate::state::ServerState;

mod answers;
pub(crate) mod failures;

use answers::{message_answer, stream_answer};
use failures::{RouteRequest, fail};

const ROUTE_TYPE: &str = "anthropic_messages";
const MEDIA_TYPE: &str = "text/event-stream";
const REQUEST_ID_HEADER: &str = "x-request-id";
const CLIENT_MODEL_KEY: &str = "_litellm_client_requested_model";

// The route's half of base_process_llm_request: keepalive wrap, pre-call, call, and the two success tails
pub(crate) struct MessagesPipeline {
    pub(crate) success: SuccessExit,
    pub(crate) pre_call: Arc<dyn PreCall<MessagesKey>>,
    pub(crate) streams: Arc<dyn MessagesStreams>,
    pub(crate) server: Arc<ServerState>,
    pub(crate) agents: Arc<AgentServices>,
    pub(crate) calls: MessagesCallParts,
    pub(crate) router_slot: Option<Arc<RouterViews>>,
    pub(crate) hooks: Arc<dyn MessagesHooks>,
    pub(crate) settings: Arc<MessagesSettings>,
}

// Everything a success tail reads once the call produced an outcome
struct AnswerInputs {
    logging: Arc<Mutex<LoggingState>>,
    answered_at: DateTime<FixedOffset>,
    data: JsonMap,
    hidden: JsonMap,
    client_model: Option<String>,
    call_id: String,
}

// What respond reads before the keepalive wrap starts the call: the client's model name and the call steps over the routing it saw
struct RequestCall {
    client_model: Option<String>,
    steps: Arc<MessagesCallSteps>,
    compaction: GatewayCompaction,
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
        let (routing, steps) = self.call_steps(&parts, &key);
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
            compaction: GatewayCompaction::from(&parts),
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
        mut parts: Parts,
        key: MessagesKey,
        request_data: JsonMap,
        call: RequestCall,
    ) -> ProducedResponse {
        let slot = HookLog::default();
        parts.extensions.insert(slot.clone());
        let (request_parts, caller, prepared) = Arc::clone(&self)
            .run_pre_call(parts, key, request_data)
            .await;
        let output = match prepared {
            Ok(ready) => ready,
            Err(failure) => {
                let request = RouteRequest {
                    key: caller,
                    parts: request_parts,
                    logging: slot
                        .0
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take()
                        .map(|state| Arc::new(Mutex::new(state))),
                };
                return Box::pin(fail(self, request, failure)).await;
            }
        };
        Box::pin(self.dispatch(request_parts, caller, output, call)).await
    }

    async fn dispatch(
        self: Arc<Self>,
        request_parts: Parts,
        caller: MessagesKey,
        mut output: PreCallOutput,
        call: RequestCall,
    ) -> ProducedResponse {
        let call_id = output.logging.litellm_call_id.clone();
        let streaming = matches!(output.data.get("stream"), Some(JsonValue::Bool(true)));
        if streaming {
            self.hooks.prepare_stream(&mut output.logging);
        }
        let logging = Arc::new(Mutex::new(output.logging));
        self.success.defer_for_guardrails(&logging, streaming).await;
        let result = run_call(&self, &call, caller.clone(), output.data, &logging).await;
        let (outcome, data, answered_at) = match result {
            Ok(finished) => finished,
            Err(failure) => {
                let request = RouteRequest {
                    key: caller,
                    parts: request_parts,
                    logging: Some(logging),
                };
                return Box::pin(fail(self, request, failure)).await;
            }
        };
        self.hooks.update_request_status(&call_id, "success");
        let base = AnswerInputs {
            logging,
            answered_at,
            data,
            hidden: JsonMap::new(),
            client_model: call.client_model,
            call_id,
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

    async fn run_pre_call(
        self: Arc<Self>,
        parts: Parts,
        mut key: MessagesKey,
        data: JsonMap,
    ) -> (Parts, MessagesKey, Result<PreCallOutput, MessagesFailure>) {
        // The anonymous key has no route. The proxy uses it to recognize pre-call failures.
        key.request_route
            .get_or_insert_with(|| parts.uri.path().to_owned());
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
    fn call_steps(
        &self,
        request: &Parts,
        key: &MessagesKey,
    ) -> (Option<Arc<dyn MessagesRouting>>, MessagesCallSteps) {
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
            user_config: user_config_router(&self.server, Some(Arc::new(key.auth.clone()))),
        };
        let mut steps = MessagesCallSteps::new(ROUTE_TYPE, parts);
        let tokenizer = request.extensions.get::<Arc<Counter>>().cloned();
        steps.agents = Some(AgentRoute {
            server: Arc::clone(&self.server),
            counter: tokenizer.map(|counter| TokenizerCounter { counter }),
            services: Arc::clone(&self.agents),
            caller: Arc::new(key.auth.clone()),
        });
        (routing, steps)
    }
}

// LiteLLM's gather(next(during), next(route_request)) over self.data: the first failure cancels the other, and what the hook writes stays on the data. Only the call side holds the request's state.
async fn run_call(
    pipeline: &MessagesPipeline,
    request: &RequestCall,
    key: MessagesKey,
    data: JsonMap,
    logging: &Arc<Mutex<LoggingState>>,
) -> Result<(MessagesOutcome, JsonMap, DateTime<FixedOffset>), MessagesFailure> {
    let is_proxy_admin = key.is_proxy_admin;
    let mut during_data = data.clone();
    let during = async move {
        let hooked = pipeline
            .hooks
            .during_call_hook(DuringCall {
                key: &key,
                data: &mut during_data,
                route_type: ROUTE_TYPE,
            })
            .await;
        match hooked {
            Ok(()) => Ok(during_data),
            Err(error) => Err(MessagesFailure {
                kind: FailureKind::from(error),
                data: during_data,
            }),
        }
    };
    let call = async move {
        request
            .steps
            .call(data.clone(), is_proxy_admin, Some(logging))
            .await
            .map(|outcome| (outcome, pipeline.success.handler.clock.now()))
            .map_err(|error| MessagesFailure::from_call(error, data))
    }
    .with_context(Context::current_with_value(request.compaction.clone()));
    let (hooked, (outcome, answered_at)) = try_join(Box::pin(during), Box::pin(call)).await?;
    Ok((outcome, hooked, answered_at))
}
