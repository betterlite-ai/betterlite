mod list;
mod stream;
mod tests;

use std::sync::{Arc, Mutex, PoisonError};

use axum::Json;
use axum::http::HeaderMap;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_completion::types::AttemptScope;
use opentelemetry::{Context, context::FutureExt as _};

use self::list::list_answer;
use self::stream::stream_answer;
use super::blocked::Asked;
use super::call_hooks::{CallFailure, Hooked};
use super::failed_call::{hook_failed, rendered, route_step};
use super::failure::internal_failure;
use super::stepped::StepRequest;
use super::{CallContext, Stepped};
use crate::api::anthropic_messages_routes::restamp::override_model;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::llm_api_exception::convert::{Raised, RouteCallError};
use crate::api::response_tail::{header_input, header_view};
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::gateway_compaction::GatewayCompaction;
use crate::app::inference::json_tail::{JsonAnswer, PipelineError, TailCall, finish_json};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::batch::RouterBatch;
use crate::app::inference::success_logging::SuccessExit;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::messages_call::batch::{BatchOutcome, BatchRouting, batch_call};
use crate::messages_call::outcome::MessagesOutcome;
use crate::state::ServerState;

const ROUTE_TYPE: &str = "acompletion";
const VERSION: &str = env!("CARGO_PKG_VERSION");

// what the batch branch did with a stepped request: answered it, or handed it on to the rest of route_request
pub(super) enum Batched {
    Answered(Box<Response>),
    Passed(Box<Hooked>),
}

pub(super) struct BatchStep<'call> {
    pub(super) request: &'call StepRequest,
    pub(super) failure: &'call Arc<FailureExit>,
    pub(super) call: &'call CallContext<'call>,
}

// what the batch answers read beside the request data
struct Answering<'call> {
    tail: TailCall<'call>,
    server: &'call Arc<ServerState>,
    logging: &'call Arc<Mutex<LoggingState>>,
    client_model: Option<&'call str>,
    call_id: &'call str,
    include: bool,
}

// route_request's comma-separated model branch, after the shared steps and the api_key or api_base branch, before user_config and every later branch
pub(super) async fn batch_chat(step: BatchStep<'_>, mut hooked: Hooked) -> Batched {
    let server = &step.request.server;
    let port = batch_port(server, &hooked);
    let mock = server.config.sections.mock_testing_params;
    let routing = port.as_ref().map(|batch| -> &dyn BatchRouting { batch });
    let called = match batch_call(ROUTE_TYPE, mock, &hooked.data, routing) {
        // _process_llm_request gathers the during-call hook with the router call
        Ok(Some(planned)) => {
            let scope = Context::current_with_value(GatewayCompaction::from(&step.request.parts));
            let run = Box::pin(planned.run().with_context(scope));
            Box::pin(hooked.hooks.during(&mut hooked.data, step.call.id, run)).await
        }
        Ok(None) => return Batched::Passed(Box::new(hooked)),
        Err(error) => Err(CallFailure::Call(error)),
    };
    let mut kept = match stepped(&step, hooked) {
        Ok(kept) => kept,
        Err(response) => return Batched::Answered(response),
    };
    let answered = match called {
        Ok(outcome) => Box::pin(batch_answer(&mut kept, step.call, outcome)).await,
        Err(CallFailure::Call(error)) => Err(LlmApiFailure::from(RouteCallError {
            route_type: ROUTE_TYPE,
            error,
        })),
        Err(CallFailure::Hook(error)) => {
            let answer = Box::pin(refused(error, &kept, step.call)).await;
            return Batched::Answered(Box::new(answer));
        }
    };
    let response = match answered {
        Ok(response) => response,
        Err(failure) => {
            let answer = Box::pin(route_step(failure, &kept, step.call, None)).await;
            rendered(answer, step.call.id, step.call.include_in_body)
        }
    };
    Batched::Answered(Box::new(response))
}

// a guardrail that refused during the calls answers with the model and stream flag of the hooked data, which holds no flat message list to read
async fn refused(error: ProxyHookError, kept: &Stepped, call: &CallContext<'_>) -> Response {
    let data = &kept.hooked.data;
    let asked = Asked {
        model: data.get("model").and_then(JsonValue::as_str),
        stream: matches!(data.get("stream"), Some(JsonValue::Bool(true))),
    };
    Box::pin(hook_failed(error, kept, asked, call, None)).await
}

// route_request reads llm_router on every call, so the branch runs only while a router is installed; each attempt gets the request's logging object and key
fn batch_port(server: &Arc<ServerState>, hooked: &Hooked) -> Option<RouterBatch> {
    server.shared.router_views.current()?;
    let calls = router_calls(server)
        .inspect_err(|error| tracing::warn!(%error, "the router's batch calls are not available"))
        .ok()?;
    let logging = LoggingHandle {
        state: Arc::clone(&hooked.logging),
        correlation: Arc::default(),
        deferred: Arc::default(),
    };
    Some(RouterBatch {
        calls: Arc::new(calls),
        scope: AttemptScope {
            logging: Some(logging),
            caller: Some(Arc::new(hooked.hooks.key.clone())),
        },
        views: Arc::clone(&server.shared.router_views),
        tasks: server.shared.http.tracker.clone(),
        redactor: Arc::clone(&server.redactor),
    })
}

async fn batch_answer(
    kept: &mut Stepped,
    call: &CallContext<'_>,
    outcome: BatchOutcome,
) -> Result<Response, LlmApiFailure> {
    let Stepped {
        hooked,
        server,
        parts,
        client_model,
        ..
    } = kept;
    let streaming = matches!(hooked.data.get("stream"), Some(JsonValue::Bool(true)));
    let answering = Answering {
        tail: TailCall {
            state: server,
            key: &hooked.hooks.key,
            request: parts,
            call_id: Some(call.id),
            version: VERSION,
        },
        server,
        logging: &hooked.logging,
        client_model: client_model.as_deref(),
        call_id: call.id,
        include: call.include_in_body,
    };
    let data = &mut hooked.data;
    let answers = match outcome {
        BatchOutcome::Fastest(winner) => return Box::pin(fastest(&answering, data, *winner)).await,
        BatchOutcome::Answers(answers) => answers,
    };
    Box::pin(list_answer(&answering, data, answers, streaming)).await
}

// the winner answers like any routed answer, with the winning group as its model
async fn fastest(
    answering: &Answering<'_>,
    data: &mut JsonMap,
    winner: MessagesOutcome,
) -> Result<Response, LlmApiFailure> {
    match winner {
        MessagesOutcome::Message { body, hidden } => {
            let cost = hidden.get("response_cost").cloned();
            let logged = logged_headers(answering, data, &hidden, cost)?;
            let finished: JsonAnswer<JsonMap> =
                finish_json(&answering.tail, data, body, hidden.clone()).await?;
            let JsonAnswer {
                mut headers,
                body: mut restamped,
            } = finished;
            // the shared tail reads no logging object, so only what the request's object adds joins its headers
            for (name, value) in &logged {
                if !headers.contains_key(name) {
                    headers.insert(name.clone(), value.clone());
                }
            }
            override_model(&mut restamped, &hidden, data, answering.client_model);
            Ok((headers, Json(restamped)).into_response())
        }
        MessagesOutcome::Stream { source, hidden } => {
            Box::pin(stream_answer(answering, data, source.items, hidden)).await
        }
    }
}

// get_custom_headers with the request's logging object, whose deployment, cost breakdown and timing the batch calls filled
fn logged_headers(
    answering: &Answering<'_>,
    data: &JsonMap,
    hidden: &JsonMap,
    cost: Option<JsonValue>,
) -> Result<HeaderMap, LlmApiFailure> {
    let tail = &answering.tail;
    let key = KeyHeaderView::from_key(tail.key).map_err(PipelineError::from)?;
    let mut input = header_input(key, tail.call_id, hidden, data, cost);
    input.version = Some(VERSION.to_owned());
    let state = answering
        .logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let view = header_view(&state);
    drop(state);
    input.logging = Some(view.map_err(|error| {
        LlmApiFailure::from(Raised {
            status: None,
            message: error.to_string(),
        })
    })?);
    let timing = tail.state.config.sections.detailed_timing;
    Ok(custom_headers(&input, timing))
}

// the request as the step left it, which the answers read and _handle_llm_api_exception logs on with its own state
fn stepped(step: &BatchStep<'_>, hooked: Hooked) -> Result<Stepped, Box<Response>> {
    let server = &step.request.server;
    let exit = SuccessExit::for_server(server)
        .map_err(|error| Box::new(internal_failure(&error.to_string(), step.call, None)))?;
    Ok(Stepped {
        hooked,
        exit,
        failure: Arc::clone(step.failure),
        server: Arc::clone(server),
        parts: step.request.parts.clone(),
        // the model the client sent, before the pre-call step routed it
        client_model: step
            .request
            .data
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        cache: None,
        routed: None,
    })
}
