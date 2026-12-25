use std::sync::{Arc, Mutex};

use axum::Json as AxumJson;
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse as _;
use betterlite_auth::auth_request_policy::bytes::check_response_size;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::failures::fail;
use super::{AnswerInputs, CLIENT_MODEL_KEY, MessagesPipeline, ROUTE_TYPE};
use crate::api::anthropic_messages_routes::errors::blocked::{decision_object, strip_total_tokens};
use crate::api::anthropic_messages_routes::errors::{FailureKind, MessagesFailure};
use crate::api::anthropic_messages_routes::hooks::{HookError, SuccessfulCall};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::anthropic_messages_routes::restamp;
use crate::api::anthropic_messages_routes::state::StreamLog;
use crate::api::response_tail;
use crate::app::inference::success_logging::FullReply;
use crate::custom_headers::custom_headers;
use crate::first_byte_sse::ProducedResponse;
use crate::messages_first_chunk::answer::first_chunk_answer;
use crate::shared_stream::call::{SharedCall, SharedSource};

pub(super) async fn stream_answer(
    pipeline: Arc<MessagesPipeline>,
    key: MessagesKey,
    inputs: AnswerInputs,
    source: SharedSource,
    parts: Parts,
) -> ProducedResponse {
    let callback = match pipeline
        .hooks
        .post_call_response_headers_hook(&key, &inputs.data, None, &parts.headers)
        .await
    {
        Ok(headers) => headers,
        Err(error) => {
            let failure = MessagesFailure {
                kind: FailureKind::from(error),
                data: inputs.data,
            };
            let logging = Some(Arc::clone(&inputs.log.state));
            return Box::pin(fail(pipeline, key, failure, logging, parts)).await;
        }
    };
    let mut headers = response_headers(
        &pipeline,
        &key,
        &inputs,
        inputs.hidden.get("response_cost").cloned(),
    );
    if let Some(additional) = callback {
        headers.extend(additional);
    }
    let stream = StreamAnswer {
        inputs,
        headers,
        source,
    };
    open_stream(pipeline, key, stream, parts).await
}

struct StreamAnswer {
    inputs: AnswerInputs,
    headers: HeaderMap,
    source: SharedSource,
}

async fn open_stream(
    pipeline: Arc<MessagesPipeline>,
    key: MessagesKey,
    stream: StreamAnswer,
    parts: Parts,
) -> ProducedResponse {
    let StreamAnswer {
        mut inputs,
        headers,
        source,
    } = stream;
    if let Some(model) = inputs.client_model.as_deref() {
        inputs.data.insert(
            CLIENT_MODEL_KEY.to_owned(),
            JsonValue::String(model.to_owned()),
        );
    }
    let call = SharedCall {
        source,
        key: key.auth,
        request_data: decision_object(&inputs.data),
        request: Some(parts),
    };
    let log = StreamLog {
        state: inputs.log.state,
        exit: inputs.log.exit,
    };
    let body = pipeline
        .streams
        .serve(call, inputs.client_model.as_deref(), Some(log))
        .await;
    first_chunk_answer(
        body,
        headers,
        None,
        pipeline.settings.include_call_id_in_error_body,
    )
    .await
}

pub(super) async fn message_answer(
    pipeline: Arc<MessagesPipeline>,
    key: MessagesKey,
    body: JsonMap,
    mut inputs: AnswerInputs,
    parts: Parts,
) -> ProducedResponse {
    match prepare_message(&pipeline, &key, body, &mut inputs).await {
        Ok(answer) => {
            let answered = Answered {
                data: inputs.data,
                logging: inputs.log.state,
                answer,
            };
            Box::pin(finish_message(pipeline, key, answered, parts)).await
        }
        Err(error) => {
            let failure = MessagesFailure {
                kind: FailureKind::from(error),
                data: inputs.data,
            };
            let logging = Some(inputs.log.state);
            Box::pin(fail(pipeline, key, failure, logging, parts)).await
        }
    }
}

async fn prepare_message(
    pipeline: &MessagesPipeline,
    key: &MessagesKey,
    body: JsonMap,
    inputs: &mut AnswerInputs,
) -> Result<MessageAnswer, HookError> {
    let mut updated = logged_hook(pipeline, key, body, inputs).await?;
    restamp::override_model(
        &mut updated,
        &inputs.hidden,
        &inputs.data,
        inputs.client_model.as_deref(),
    );
    let cost = response_tail::header_cost(&inputs.hidden, &inputs.data);
    let headers = response_headers(pipeline, key, inputs, cost);
    response_tail::finish_body(&mut updated, &inputs.data);
    Ok(MessageAnswer {
        body: updated,
        headers,
    })
}

// wrapper_async logs the call's own body, before the post-call hook or after it as the guardrail deferral says
async fn logged_hook(
    pipeline: &MessagesPipeline,
    key: &MessagesKey,
    body: JsonMap,
    inputs: &mut AnswerInputs,
) -> Result<JsonMap, HookError> {
    let response = serde_json::to_value(&body)
        .and_then(serde_json::from_value)
        .map_err(|error| HookError::Other {
            message: format!("the messages answer is not JSON: {error}"),
        })?;
    let reply = FullReply {
        result: SuccessResult::Other(response),
        answered_at: inputs.log.answered_at,
    };
    let post_call = pipeline.hooks.post_call_success_hook(SuccessfulCall {
        key,
        data: &mut inputs.data,
        route_type: ROUTE_TYPE,
        body,
    });
    let log = &inputs.log;
    log.exit.log_around_hook(&log.state, reply, post_call).await
}

struct MessageAnswer {
    body: JsonMap,
    headers: HeaderMap,
}

// a prepared answer with the request data and the request's own state a late failure is reported with
struct Answered {
    data: JsonMap,
    logging: Arc<Mutex<LoggingState>>,
    answer: MessageAnswer,
}

async fn finish_message(
    pipeline: Arc<MessagesPipeline>,
    key: MessagesKey,
    answered: Answered,
    parts: Parts,
) -> ProducedResponse {
    let Answered {
        data,
        logging,
        mut answer,
    } = answered;
    match pipeline
        .hooks
        .post_call_response_headers_hook(&key, &data, Some(&answer.body), &parts.headers)
        .await
    {
        Ok(Some(callback)) => answer.headers.extend(callback),
        Ok(None) => {}
        Err(error) => {
            let failure = MessagesFailure {
                kind: FailureKind::from(error),
                data,
            };
            return Box::pin(fail(pipeline, key, failure, Some(logging), parts)).await;
        }
    }
    let serialized = JsonValue::Object(answer.body.clone()).to_string();
    if let Err(error) = check_response_size(
        serialized.as_bytes(),
        pipeline.settings.max_response_size_mb,
    ) {
        let failure = MessagesFailure {
            kind: FailureKind::Proxy(Box::new(error.into_proxy_exception())),
            data,
        };
        return Box::pin(fail(pipeline, key, failure, Some(logging), parts)).await;
    }
    if pipeline.settings.strip_anthropic_total_tokens {
        strip_total_tokens(&mut answer.body);
    }
    let mut response = (StatusCode::OK, AxumJson(answer.body)).into_response();
    response.headers_mut().extend(answer.headers);
    ProducedResponse::Plain(response)
}

fn response_headers(
    pipeline: &MessagesPipeline,
    key: &MessagesKey,
    inputs: &AnswerInputs,
    cost: Option<JsonValue>,
) -> HeaderMap {
    let mut input = response_tail::header_input(
        key.headers.clone(),
        Some(&inputs.call_id),
        &inputs.hidden,
        &inputs.data,
        cost,
    );
    input.version = Some(pipeline.settings.version.clone());
    custom_headers(&input, pipeline.settings.detailed_timing)
}
