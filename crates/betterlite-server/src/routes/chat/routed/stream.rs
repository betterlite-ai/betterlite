use opentelemetry::{Context, context::FutureExt as _};
use std::sync::Mutex;
use std::time::Duration;

use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::completion_request::ports::ProviderLookup;
use futures_util::StreamExt as _;
use futures_util::stream;

use super::RoutedError;
use super::headers::routed_headers;
use crate::api::anthropic_messages_routes::errors::blocked::decision_object;
use crate::app::inference::chat_stream::DeploymentSlot;
use crate::app::inference::completion_target::Client;
use crate::routes::chat::failure::internal_failure;
use crate::routes::chat::streaming::items::relay_failure;
use crate::routes::chat::streaming::render::{StreamAnswer, render_with_headers};
use crate::routes::chat::{CallContext, ChatRouteState, PreparedChat};
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::{ItemStream, StreamFailure};
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

const EVENT_STREAM: &str = "text/event-stream; charset=utf-8";

type StreamParts = (
    HeaderMap,
    ChatDeployment,
    Option<DeploymentSlot>,
    JsonObject,
);

// B8633's generator over the router's stream: its chunks, the deployment that answered, and the headers its hidden params give before the first frame
pub(super) async fn routed_stream(
    source: SharedSource,
    hidden: &JsonMap,
    call: &CallContext<'_>,
    state: &ChatRouteState,
    prepared: PreparedChat,
) -> Response {
    let (headers, deployment, slot, params) = match stream_parts(state, hidden, call, &prepared) {
        Ok(parts) => parts,
        Err(error) => return internal_failure(&error.to_string(), call, None),
    };
    let answer = ChatStreamAnswer {
        body: stream::empty().boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    };
    let streamed = StreamAnswer {
        answer,
        headers,
        deployment: &deployment,
    };
    let routed = prepared.routed(slot, call.started);
    let items = RoutedItems(Mutex::new(Some(source.items)), params);
    Box::pin(render_with_headers(streamed, call, state, routed))
        .with_context(Context::current_with_value(items))
        .await
}

fn stream_parts(
    state: &ChatRouteState,
    hidden: &JsonMap,
    call: &CallContext<'_>,
    prepared: &PreparedChat,
) -> Result<StreamParts, RoutedError> {
    let step = prepared.stepped.as_ref().ok_or(RoutedError::Unstepped)?;
    let (mut headers, group) = routed_headers(step, hidden, call.id)?;
    let mut params = decision_object(hidden);
    if let (Some(name), Some(Json::Object(extra))) = (group, params.get_mut("additional_headers")) {
        extra.insert("x-litellm-model-group".to_owned(), Json::Text(name));
    }
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(EVENT_STREAM));
    let (deployment, slot) = stream_deployment(state, &step.server, hidden)?;
    Ok((headers, deployment, slot, params))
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

// The generator takes the iterator once during setup, before the first read.
pub(in crate::routes::chat) struct RoutedItems(
    pub(in crate::routes::chat) Mutex<Option<ItemStream>>,
    pub(in crate::routes::chat) JsonObject,
);

pub(in crate::routes::chat) async fn event(
    items: &mut ItemStream,
    hidden: &mut JsonObject,
) -> Result<Vec<u8>, StreamFailure> {
    match items.next().await.transpose()? {
        Some(StreamItem::Bytes(bytes)) => Ok(bytes.to_vec()),
        Some(StreamItem::Text(text)) => Ok(text.into_bytes()),
        Some(StreamItem::Chunk(chunk)) => {
            hidden.extend(chunk.hidden);
            serde_json::to_vec(&chunk.body).map_err(|error| relay_failure(&error))
        }
        None => Ok(b"[DONE]".to_vec()),
    }
}

mod tests;
