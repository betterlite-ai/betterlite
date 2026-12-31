mod list;

use std::io;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use axum::Json;
use axum::body::Bytes;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};

use self::list::listed;
use super::call_hooks::Hooked;
use super::failed_call::{rendered, route_step};
use super::failure::internal_failure;
use super::stepped::StepRequest;
use super::{CallContext, Stepped};
use crate::api::anthropic_messages_routes::restamp::override_model;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::llm_api_exception::convert::{Raised, RouteCallError};
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, disconnect_cleanup};
use crate::app::inference::chat_stream::{CLIENT_MODEL_KEY, logged_request};
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::json_tail::{
    JsonAnswer, PipelineError, TailCall, finish_json, hooked_headers, success_headers,
};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::batch::RouterBatch;
use crate::app::inference::router_routing::failure::stream_failure;
use crate::app::inference::stream_generator::stream_generator;
use crate::app::inference::success_logging::SuccessExit;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::messages_call::batch::{BatchOutcome, BatchRouting, call_batch};
use crate::messages_call::outcome::MessagesOutcome;
use crate::proxy_logging::state::route_hooks::post_call_success_hook;
use crate::routes::completions::streaming::chunks::first_answer;
use crate::sse_data_generator::types::{ItemStream, StreamFailure, StreamSource};
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;
use crate::stream_cleanup::ports::RequestLogging;

const ROUTE_TYPE: &str = "acompletion";
const VERSION: &str = env!("CARGO_PKG_VERSION");
// LiteLLM's async_data_generator fails on the list's missing __aiter__ before its first chunk
const LIST_STREAM: &str = "a batch completion answers a list, which cannot be streamed";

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
pub(super) async fn batch_chat(step: BatchStep<'_>, hooked: Hooked) -> Batched {
    let server = &step.request.server;
    let port = batch_port(server, &hooked.logging);
    let mock = server.config.sections.mock_testing_params;
    let routing = port.as_ref().map(|batch| -> &dyn BatchRouting { batch });
    let result = Box::pin(call_batch(ROUTE_TYPE, mock, &hooked.data, routing)).await;
    let called = match result {
        Ok(Some(outcome)) => Ok(outcome),
        Ok(None) => return Batched::Passed(Box::new(hooked)),
        Err(error) => Err(LlmApiFailure::from(RouteCallError {
            route_type: ROUTE_TYPE,
            error,
        })),
    };
    let mut kept = match stepped(&step, hooked) {
        Ok(kept) => kept,
        Err(response) => return Batched::Answered(response),
    };
    let answered = match called {
        Ok(outcome) => Box::pin(batch_answer(&mut kept, step.call, outcome)).await,
        Err(failure) => Err(failure),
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

// route_request reads llm_router on every call, so the branch runs only while a router is installed
fn batch_port(
    server: &Arc<ServerState>,
    logging: &Arc<Mutex<LoggingState>>,
) -> Option<RouterBatch> {
    server.shared.router_views.current()?;
    let calls = router_calls(server)
        .inspect_err(|error| tracing::warn!(%error, "the router's batch calls are not available"))
        .ok()?;
    Some(RouterBatch {
        calls: Arc::new(calls),
        logging: Some(LoggingHandle {
            state: Arc::clone(logging),
            correlation: Arc::default(),
            deferred: Arc::default(),
        }),
        views: Arc::clone(&server.shared.router_views),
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
    // a streaming request hands the list to the stream generator, so every stream it holds is dropped unread
    let list = if streaming {
        drop(answers);
        None
    } else {
        listed(answers)
    };
    match list {
        Some(answered) => Box::pin(list_answer(&answering, data, answered)).await,
        None => {
            let failing = stream::iter([Err::<StreamItem, StreamFailure>(stream_failure(
                LIST_STREAM.to_owned(),
            ))]);
            Box::pin(stream_answer(
                &answering,
                data,
                failing.boxed(),
                JsonMap::new(),
            ))
            .await
        }
    }
}

// the winner answers like any routed answer, with the winning group as its model
async fn fastest(
    answering: &Answering<'_>,
    data: &mut JsonMap,
    winner: MessagesOutcome,
) -> Result<Response, LlmApiFailure> {
    match winner {
        MessagesOutcome::Message { body, hidden } => {
            let finished: JsonAnswer<JsonMap> =
                finish_json(&answering.tail, data, body, hidden.clone()).await?;
            let JsonAnswer {
                headers,
                body: mut restamped,
            } = finished;
            override_model(&mut restamped, &hidden, data, answering.client_model);
            Ok((headers, Json(restamped)).into_response())
        }
        MessagesOutcome::Stream { source, hidden } => {
            Box::pin(stream_answer(answering, data, source.items, hidden)).await
        }
    }
}

// chat_completion returns the list as it is, after the success hook; a list carries no _hidden_params, so the headers read none
async fn list_answer(
    answering: &Answering<'_>,
    data: &mut JsonMap,
    list: JsonValue,
) -> Result<Response, LlmApiFailure> {
    let tail = &answering.tail;
    let logging = &tail.state.shared.proxy_logging;
    let answered = post_call_success_hook(logging, data, tail.key, list).await?;
    let custom = success_headers(tail, data, &JsonMap::new(), None)?;
    let headers = hooked_headers(tail, data, &answered, custom).await;
    Ok((headers, Json(answered)).into_response())
}

// the stream's headers before its first byte, then the first chunk decides the answer as create_response does
async fn stream_answer(
    answering: &Answering<'_>,
    data: &JsonMap,
    items: ItemStream,
    hidden: JsonMap,
) -> Result<Response, LlmApiFailure> {
    let tail = &answering.tail;
    let cost = hidden.get("response_cost").cloned();
    let custom = success_headers(tail, data, &hidden, cost)?;
    let headers = hooked_headers(tail, data, &JsonValue::Null, custom).await;
    let source = StreamSource {
        items,
        hidden: serde_json::from_value::<JsonObject>(JsonValue::Object(hidden))
            .map_err(PipelineError::from)?,
        snapshot: None,
    };
    let frames = Box::pin(generated(answering, data, source)).await?;
    Ok(first_answer(frames, &headers, answering.include).await)
}

// select_data_generator's stream, with B8605's cleanup over the request's logging state
async fn generated(
    answering: &Answering<'_>,
    data: &JsonMap,
    source: StreamSource,
) -> Result<BoxStream<'static, Result<Bytes, io::Error>>, LlmApiFailure> {
    let server = answering.server;
    let logged = logged_request(server, Some(answering.logging), None).map_err(|error| {
        LlmApiFailure::from(Raised {
            status: None,
            message: error.to_string(),
        })
    })?;
    let logging: Arc<dyn RequestLogging> = Arc::new(ChatRequestLogging {
        logged,
        tracker: server.shared.http.tracker.clone(),
        now: SystemTime::now,
    });
    let cleanup = disconnect_cleanup(server, logging, answering.call_id);
    let generator = stream_generator(server, Arc::new(cleanup), None).await;
    let mut request_data = data.clone();
    // _process_llm_request hands the stream generators the model the client asked for
    if let Some(model) = answering.client_model {
        request_data.insert(CLIENT_MODEL_KEY.to_owned(), JsonValue::from(model));
    }
    Ok(generator.generate(GeneratorInput {
        response: source,
        key: answering.tail.key.clone(),
        request_data: request_data.into_iter().collect(),
        request: Some(answering.tail.request.clone()),
        responses_stream_errors: false,
    }))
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
    })
}
