use std::sync::Arc;
use std::time::SystemTime;

use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_openai::chat::deployment::ChatDeployment;
use futures_util::StreamExt as _;

use super::relay::relay_bytes;
use crate::app::inference::chat_stream::{
    CLIENT_MODEL_KEY, ChatStreamError, ChatStreamInput, StreamCaller, chat_stream,
    guardrail_headers,
};
use crate::routes::chat::call_hooks::Hooked;
use crate::routes::chat::failure::internal_failure;
use crate::routes::chat::headers::stream_headers;
use crate::routes::chat::{CallContext, ChatRouteState, PreparedChat, Stepped};
use crate::routes::completions::streaming::chunks::first_answer;

pub(crate) async fn render_stream(
    answer: ChatStreamAnswer,
    deployment: &ChatDeployment,
    call: &CallContext<'_>,
    state: &ChatRouteState,
    prepared: PreparedChat,
) -> Response {
    let PreparedChat {
        request,
        stream,
        stepped,
        ..
    } = prepared;
    let mut resolved = route_headers(&answer, deployment, call);
    let built = match Box::pin(resolved_caller(stepped, stream, &mut resolved)).await {
        Ok(built) => built,
        Err(error) => return internal_failure(&error.to_string(), call, Some(deployment)),
    };
    // the bare route has no server to build the generator from, so it keeps the plain relay
    let frames = match built {
        Some(caller) => {
            let input = ChatStreamInput {
                upstream: answer.body,
                upstream_headers: &answer.upstream_headers,
                caller,
                deployment,
                request: &request,
                executor: Arc::clone(&state.executor),
                call_id: call.id,
                now: SystemTime::now,
                counter: Arc::clone(&state.counter),
            };
            match Box::pin(chat_stream(input)).await {
                Ok(frames) => frames,
                Err(error) => return internal_failure(&error.to_string(), call, Some(deployment)),
            }
        }
        None => relay_bytes(
            answer,
            &request,
            deployment,
            Arc::clone(&state.executor),
            Arc::clone(&state.counter),
        )
        .boxed(),
    };
    first_answer(frames, &resolved, call.include_in_body).await
}

fn route_headers(
    answer: &ChatStreamAnswer,
    deployment: &ChatDeployment,
    call: &CallContext<'_>,
) -> HeaderMap {
    let mut resolved = stream_headers(
        &answer.upstream_headers,
        deployment,
        call.id,
        answer.upstream_time,
        call.started.elapsed(),
    );
    // first_chunk_answer's streaming branch adds the buffering headers back; a JSON error keeps the deployment set.
    resolved.remove("cache-control");
    resolved.remove("x-accel-buffering");
    resolved
}

// a stepped request builds its caller after the headers hook; a bare one adds its guardrail headers to the route's
async fn resolved_caller(
    stepped: Option<Stepped>,
    stream: Option<StreamCaller>,
    headers: &mut HeaderMap,
) -> Result<Option<StreamCaller>, ChatStreamError> {
    if let Some(step) = stepped {
        return Box::pin(stepped_caller(step, headers)).await.map(Some);
    }
    if let Some(bare) = &stream {
        guardrail_headers(headers, &bare.data);
    }
    Ok(stream)
}

// a stepped request's caller: the headers hook answers before the body starts, and the stream hands on the hooked data
async fn stepped_caller(
    step: Stepped,
    headers: &mut HeaderMap,
) -> Result<StreamCaller, ChatStreamError> {
    let Stepped {
        hooked:
            Hooked {
                hooks,
                mut data,
                logging,
                ..
            },
        server,
        parts,
        client_model,
        cache,
        failure,
        ..
    } = step;
    hooks.stream_headers(&data, headers).await;
    // _process_llm_request hands the stream generators the model the client asked for
    if let Some(model) = client_model {
        data.insert(CLIENT_MODEL_KEY.to_owned(), JsonValue::String(model));
    }
    let converted = serde_json::from_value(JsonValue::Object(data))
        .map_err(|source| ChatStreamError::RequestData { source })?;
    Ok(StreamCaller {
        server,
        source_key: Some(hooks.key),
        data: converted,
        parts,
        logging: Some(logging),
        cache,
        failure: Some(failure),
    })
}
