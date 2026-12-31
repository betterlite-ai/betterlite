use std::sync::Arc;

use axum::Json as AxumJson;
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse as _;
use betterlite_auth::auth_request_policy::bytes::check_response_size;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::failures::fail;
use super::{AnswerInputs, CLIENT_MODEL_KEY, MessagesPipeline, ROUTE_TYPE};
use crate::api::anthropic_messages_routes::errors::blocked::{decision_object, strip_total_tokens};
use crate::api::anthropic_messages_routes::errors::{FailureKind, MessagesFailure};
use crate::api::anthropic_messages_routes::hooks::{HookError, SuccessfulCall};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::anthropic_messages_routes::restamp;
use crate::api::response_tail;
use crate::app::inference::stream_generator::native::NativeLog;
use crate::app::inference::success_logging::FullReply;
use crate::app::inference::success_logging::deferred::StreamSuccess;
use crate::app::inference::success_logging::write_back::{metadata_snapshot, write_back_edits};
use crate::custom_headers::custom_headers;
use crate::first_byte_sse::ProducedResponse;
use crate::messages_first_chunk::answer::first_chunk_answer;
use crate::pre_call::route_type::RouteType;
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
            return Box::pin(fail(pipeline, key, failure, parts)).await;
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
    mut parts: Parts,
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
    // The generator has the server ports, while only the pipeline knows the request's logging object.
    parts.extensions.insert(NativeLog {
        route_type: RouteType::AnthropicMessages,
        success: Arc::new(StreamSuccess {
            state: inputs.logging,
            exit: pipeline.success.clone(),
        }),
    });
    let call = SharedCall {
        source,
        key: key.auth,
        request_data: decision_object(&inputs.data),
        request: Some(parts),
    };
    let body = pipeline
        .streams
        .serve(call, inputs.client_model.as_deref())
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
        Ok(answer) => Box::pin(finish_message(pipeline, key, inputs.data, answer, parts)).await,
        Err(error) => {
            let failure = MessagesFailure {
                kind: FailureKind::from(error),
                data: inputs.data,
            };
            Box::pin(fail(pipeline, key, failure, parts)).await
        }
    }
}

fn logged_reply(body: &JsonMap, inputs: &AnswerInputs) -> FullReply {
    let mut logged = decision_object(body);
    if let Some(JsonValue::Bool(hit)) = inputs.hidden.get("cache_hit") {
        let hidden = JsonObject::from([("cache_hit".to_owned(), Json::Bool(*hit))]);
        logged.insert("_hidden_params".to_owned(), Json::Object(hidden));
    }
    FullReply {
        result: SuccessResult::Other(Json::Object(logged)),
        answered_at: inputs.answered_at,
    }
}

async fn prepare_message(
    pipeline: &MessagesPipeline,
    key: &MessagesKey,
    body: JsonMap,
    inputs: &mut AnswerInputs,
) -> Result<MessageAnswer, HookError> {
    let reply = logged_reply(&body, inputs);
    let post_call = async {
        let before = metadata_snapshot(&inputs.data);
        let result = pipeline
            .hooks
            .post_call_success_hook(SuccessfulCall {
                key,
                data: &mut inputs.data,
                route_type: ROUTE_TYPE,
                body,
            })
            .await;
        write_back_edits(&inputs.logging, &before, &inputs.data);
        result
    };
    let mut updated = pipeline
        .success
        .log_around_hook(&inputs.logging, reply, post_call)
        .await?;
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

struct MessageAnswer {
    body: JsonMap,
    headers: HeaderMap,
}

async fn finish_message(
    pipeline: Arc<MessagesPipeline>,
    key: MessagesKey,
    data: JsonMap,
    mut answer: MessageAnswer,
    parts: Parts,
) -> ProducedResponse {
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
            return Box::pin(fail(pipeline, key, failure, parts)).await;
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
        return Box::pin(fail(pipeline, key, failure, parts)).await;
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
