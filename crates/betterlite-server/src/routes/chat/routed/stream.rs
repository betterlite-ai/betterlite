use std::sync::PoisonError;
use std::time::Duration;

use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_http::error::HttpError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::completion_request::ports::ProviderLookup;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};

use super::RoutedError;
use super::headers::routed_headers;
use crate::app::inference::chat_stream::DeploymentSlot;
use crate::app::inference::completion_target::Client;
use crate::routes::chat::cached::DONE_FRAME;
use crate::routes::chat::failure::internal_failure;
use crate::routes::chat::streaming::render::{StreamAnswer, render_with_headers};
use crate::routes::chat::{CallContext, ChatRouteState, PreparedChat};
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::{ItemStream, StreamFailure};
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;
use crate::stream_chunks::frames::sse_data_frame;

const EVENT_STREAM: &str = "text/event-stream; charset=utf-8";

type StreamParts = (HeaderMap, ChatDeployment, Option<DeploymentSlot>);

// B8633's generator over the router's stream: its chunks, the deployment that answered, and the headers its hidden params give before the first frame
pub(super) async fn routed_stream(
    source: SharedSource,
    hidden: &JsonMap,
    call: &CallContext<'_>,
    state: &ChatRouteState,
    prepared: PreparedChat,
) -> Response {
    let (headers, deployment, slot) = match stream_parts(state, hidden, call, &prepared) {
        Ok(parts) => parts,
        Err(error) => return internal_failure(&error.to_string(), call, None),
    };
    let answer = ChatStreamAnswer {
        body: sse_frames(source.items),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    };
    let streamed = StreamAnswer {
        answer,
        headers,
        deployment: &deployment,
    };
    let routed = prepared.routed(slot, call.started);
    Box::pin(render_with_headers(streamed, call, state, routed)).await
}

fn stream_parts(
    state: &ChatRouteState,
    hidden: &JsonMap,
    call: &CallContext<'_>,
    prepared: &PreparedChat,
) -> Result<StreamParts, RoutedError> {
    let step = prepared.stepped.as_ref().ok_or(RoutedError::Unstepped)?;
    let (mut headers, _group) = {
        let logging = step
            .hooked
            .logging
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        routed_headers(step, &logging, hidden, call.id).map_err(Box::new)?
    };
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(EVENT_STREAM));
    let (deployment, slot) = stream_deployment(state, &step.server, hidden)?;
    Ok((headers, deployment, slot))
}

// the startup row the router answered from, whose slot the stream's pricing reads; a deployment the live router added after startup is resolved from its model name
fn stream_deployment(
    state: &ChatRouteState,
    server: &ServerState,
    hidden: &JsonMap,
) -> Result<(ChatDeployment, Option<DeploymentSlot>), RoutedError> {
    let id = hidden
        .get("model_id")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let mut rows = state.executor.deployments.iter().enumerate();
    if let Some((index, row)) = rows.find(|(_, row)| row.model_id == id) {
        return Ok((row.clone(), Some(DeploymentSlot(index))));
    }
    let model = hidden.get("litellm_model_name").and_then(JsonValue::as_str);
    let lookup = ProviderLookup {
        model: model.unwrap_or(id),
        custom_llm_provider: None,
        api_base: None,
        api_key: None,
    };
    let client = Client::over_calls(server, server.chat_calls()?);
    let mut deployment = client.deployment(&lookup).map_err(Box::new)?;
    deployment.model_id = id.to_owned();
    Ok((deployment, None))
}

// the router's chunks as the provider's SSE frames, so the generator restamps and frames them like any provider stream
fn sse_frames(items: ItemStream) -> BoxStream<'static, Result<Vec<u8>, HttpError>> {
    let done = stream::once(async { Ok(DONE_FRAME.to_vec()) });
    items
        .map(|item| Ok(sse_data_frame(&event_text(item)).into_bytes()))
        .chain(done)
        .boxed()
}

fn event_text(item: Result<StreamItem, StreamFailure>) -> String {
    match item {
        Ok(StreamItem::Bytes(chunk)) => String::from_utf8_lossy(&chunk).into_owned(),
        Ok(StreamItem::Text(text)) => text,
        Ok(StreamItem::Chunk(chunk)) => serde_json::to_string(&chunk.body)
            .unwrap_or_else(|error| error_event(&error.to_string(), None)),
        Err(failure) => error_event(&failure.message, failure.status_code),
    }
}

// a failed read as the provider's own error event, which the generator raises with its message and status
fn error_event(message: &str, status: Option<u16>) -> String {
    let mut fields = JsonMap::new();
    fields.insert("message".to_owned(), JsonValue::from(message));
    if let Some(code) = status {
        fields.insert("code".to_owned(), JsonValue::from(code.to_string()));
    }
    JsonValue::from_iter([("error", JsonValue::Object(fields))]).to_string()
}

mod tests;
