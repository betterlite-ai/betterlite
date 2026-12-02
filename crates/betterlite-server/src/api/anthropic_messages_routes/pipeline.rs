use std::sync::Arc;

use axum::http::request::Parts;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::anthropic_messages_routes::errors::answer::sse_wrap_failure;
use crate::api::anthropic_messages_routes::errors::{FailureKind, MessagesFailure};
use crate::api::anthropic_messages_routes::hooks::{DuringCall, MessagesHooks};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::anthropic_messages_routes::state::MessagesSettings;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::first_byte_sse::{ProducedResponse, open_sse_before_first_byte};
use crate::keepalive_interval::{PingSetting, ttft_interval_for};
use crate::messages_call::MessagesCallSteps;
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting};
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput};
use crate::shared_stream::generator::SharedStreamGenerator;
use crate::shared_stream::passthrough::PassThroughHooks;
use crate::sse_error_frames::SseFailure;

mod answers;
mod failures;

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
}

// Everything a success tail reads once the call produced an outcome
struct AnswerInputs {
    data: JsonMap,
    hidden: JsonMap,
    client_model: Option<String>,
    call_id: String,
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
        let interval = match routing_port {
            Some(port) => ttft_interval_for(Some(port), &request_value, keepalive),
            None => ttft_interval_for(None, &request_value, keepalive),
        }
        .map(|duration| PingSetting::Seconds(duration.as_secs_f64()));
        let pipeline = Arc::clone(self);
        let produced = async move {
            Ok::<ProducedResponse, SseFailure>(
                pipeline.produce(parts, key, data, client_model).await,
            )
        };
        match open_sse_before_first_byte(produced, interval, MEDIA_TYPE, None).await {
            Ok(response) => response,
            Err(failure) => sse_wrap_failure(&failure),
        }
    }

    async fn produce(
        self: Arc<Self>,
        parts: Parts,
        key: MessagesKey,
        body: JsonMap,
        client_model: Option<String>,
    ) -> ProducedResponse {
        let (parts, key, output) = Arc::clone(&self).run_pre_call(parts, key, body).await;
        let output = match output {
            Ok(output) => output,
            Err(failure) => return self.fail(key, failure, parts).await,
        };
        let call_id = output.logging.litellm_call_id;
        let data = output.data;
        let outcome = match run_call(
            Arc::clone(&self.hooks),
            Arc::clone(&self.calls),
            key.clone(),
            data.clone(),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(failure) => return self.fail(key, failure, parts).await,
        };
        self.hooks.update_request_status(&call_id, "success");
        let base = AnswerInputs {
            data,
            hidden: JsonMap::new(),
            client_model,
            call_id,
        };
        match outcome {
            MessagesOutcome::Stream { source, hidden } => {
                let answer = AnswerInputs { hidden, ..base };
                self.stream_answer(key, answer, source, parts).await
            }
            MessagesOutcome::Message { body, hidden } => {
                let answer = AnswerInputs { hidden, ..base };
                self.message_answer(key, body, answer, parts).await
            }
        }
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

// LiteLLM's gather(next(during), next(route_request)): the first failure cancels the other.
async fn run_call(
    hooks: Arc<dyn MessagesHooks>,
    calls: Arc<MessagesCallSteps>,
    key: MessagesKey,
    data: JsonMap,
) -> Result<MessagesOutcome, MessagesFailure> {
    let is_proxy_admin = key.is_proxy_admin;
    let during_data = data.clone();
    let mut during = Box::pin(async move {
        hooks
            .during_call_hook(DuringCall {
                key: &key,
                data: &during_data,
                route_type: ROUTE_TYPE,
            })
            .await
    });
    let route_data = data.clone();
    let mut call = Box::pin(async move { calls.call(route_data, is_proxy_admin).await });
    let mut during_done = false;
    let mut call_done: Option<MessagesOutcome> = None;
    loop {
        tokio::select! {
            result = &mut during, if !during_done => {
                match result {
                    Ok(()) => during_done = true,
                    Err(error) => {
                        return Err(MessagesFailure {
                            kind: FailureKind::from(error),
                            data: data.clone(),
                        });
                    }
                }
            }
            result = &mut call, if call_done.is_none() => {
                match result {
                    Ok(outcome) => call_done = Some(outcome),
                    Err(error) => return Err(MessagesFailure::from_call(error, data.clone())),
                }
            }
        }
        if during_done && let Some(outcome) = call_done.take() {
            return Ok(outcome);
        }
    }
}
