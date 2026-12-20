use std::sync::Arc;
use std::time::SystemTime;

use axum::response::Response;
use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use futures_util::StreamExt as _;

use super::relay::relay_bytes;
use crate::app::inference::chat_stream::{ChatStreamInput, chat_stream, guardrail_headers};
use crate::routes::chat::failure::internal_failure;
use crate::routes::chat::headers::stream_headers;
use crate::routes::chat::{CallContext, PreparedChat};
use crate::routes::completions::streaming::chunks::{Origin, first_answer};

pub(crate) async fn render_stream(
    answer: ChatStreamAnswer,
    deployment: &ChatDeployment,
    call: &CallContext<'_>,
    executor: &Arc<ChatExecutor>,
    prepared: PreparedChat,
) -> Response {
    let request = &prepared.request;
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
    guardrail_headers(&mut resolved, prepared.stream.as_ref());
    // the bare route has no server to build the generator from, so it keeps the plain relay
    let frames = match prepared.stream {
        Some(caller) => {
            let input = ChatStreamInput {
                upstream: answer.body,
                upstream_headers: &answer.upstream_headers,
                caller,
                deployment,
                request,
                executor: Arc::clone(executor),
                call_id: call.id,
                now: SystemTime::now,
            };
            match Box::pin(chat_stream(input)).await {
                Ok(frames) => frames,
                Err(error) => return internal_failure(&error.to_string(), call, Some(deployment)),
            }
        }
        None => relay_bytes(
            answer.body,
            request,
            Origin::from(deployment),
            Arc::clone(executor),
        )
        .boxed(),
    };
    first_answer(frames, &resolved, call.include_in_body).await
}
