use opentelemetry::{Context, context::FutureExt as _};
use std::mem;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::operation::chat::{ChatCompletionAnswer, ChatStreamAnswer};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::completion_request::ports::ProviderLookup;
use futures_util::{StreamExt as _, stream};

use super::RoutedError;
use super::headers::routed_headers;
use crate::api::anthropic_messages_routes::errors::blocked::decision_object;
use crate::app::inference::chat_stream::DeploymentSlot;
use crate::app::inference::completion_target::Client;
use crate::app::inference::router_routing::completion::FirstRead;
use crate::messages_call::outcome::MessagesOutcome;
use crate::routes::chat::streaming::items::relay_failure;
use crate::routes::chat::streaming::render::render_stream;
use crate::routes::chat::{CallContext, ChatRouteState, PreparedChat};
use crate::routes::chat::{answer::completion_response, cached::store_answer};
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::{ItemStream, StreamFailure};
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

const EVENT_STREAM: &str = "text/event-stream; charset=utf-8";
const ADDITIONAL_HEADERS: &str = "additional_headers";
const MODEL_GROUP: &str = "x-litellm-model-group";

pub(super) async fn routed_answer(
    mut outcome: MessagesOutcome,
    call: &CallContext<'_>,
    state: &ChatRouteState,
    mut prepared: PreparedChat,
) -> Result<Response, RoutedError> {
    let step = prepared.stepped.as_mut().ok_or(RoutedError::Unstepped)?;
    refresh(&mut outcome).await?;
    let params = outcome.hidden_mut();
    let (mut headers, group) = routed_headers(step, params, call.id)?;
    let model = step.hooked.data.get("model").and_then(JsonValue::as_str);
    let (mut deployment, slot) = stream_deployment(state, &step.server, params, model)?;
    step.parts.extensions.remove::<(DeploymentSlot, Instant)>();
    if let Some(row) = slot {
        step.parts.extensions.insert((row, call.started));
    }
    if let Some(name) = &group {
        deployment.model_group.clone_from(name);
    }
    match outcome {
        MessagesOutcome::Message { body, hidden } => {
            let answer = ChatCompletionAnswer {
                body: serde_json::to_vec(&body)?,
                upstream_headers: HeaderMap::new(),
                upstream_time: Duration::ZERO,
            };
            step.routed = Some((headers, hidden));
            store_answer(&prepared, &answer);
            Ok(Box::pin(completion_response(answer, &deployment, call, prepared)).await)
        }
        MessagesOutcome::Stream { source, hidden } => {
            headers.insert("content-type", HeaderValue::from_static(EVENT_STREAM));
            let items = routed_items(source, &hidden, group);
            step.routed = Some((headers, hidden));
            let answer = ChatStreamAnswer {
                body: stream::empty().boxed(),
                upstream_headers: HeaderMap::new(),
                upstream_time: Duration::ZERO,
            };
            let render = render_stream(answer, &deployment, call, state, prepared);
            let context = Context::current_with_value(items);
            Ok(Box::pin(render).with_context(context).await)
        }
    }
}

// A fallback can replace the deployment, billing slot and response headers on the first read.
async fn refresh(outcome: &mut MessagesOutcome) -> Result<(), RoutedError> {
    let MessagesOutcome::Stream { source, hidden } = outcome else {
        return Ok(());
    };
    let rest = mem::replace(&mut source.items, stream::empty().boxed());
    let mut items = Box::pin(rest.peekable());
    let context = Context::current_with_value(FirstRead::default());
    items.as_mut().peek().with_context(context.clone()).await;
    let seen = context.get::<FirstRead>().and_then(|first| {
        let mut slot = first.0.lock().unwrap_or_else(PoisonError::into_inner);
        slot.take()
    });
    if let Some(adopted) = seen {
        *hidden = transcode(&adopted)?;
    }
    source.items = items;
    Ok(())
}

fn routed_items(source: SharedSource, hidden: &JsonMap, group: Option<String>) -> RoutedItems {
    let mut metadata = decision_object(hidden);
    if let (Some(name), Some(Json::Object(extra))) = (group, metadata.get_mut(ADDITIONAL_HEADERS)) {
        extra.insert(MODEL_GROUP.to_owned(), Json::Text(name));
    }
    RoutedItems(Mutex::new(Some(source.items)), metadata)
}

// the startup row the router answered from, whose slot the stream's pricing reads; a deployment the live router added after startup is resolved from its model name
fn stream_deployment(
    state: &ChatRouteState,
    server: &ServerState,
    hidden: &JsonMap,
    requested: Option<&str>,
) -> Result<(ChatDeployment, Option<DeploymentSlot>), RoutedError> {
    let text = |key: &str| hidden.get(key).and_then(JsonValue::as_str);
    let id = text("model_id").unwrap_or_default();
    let mut rows = state.executor.deployments.iter().enumerate();
    if let Some((index, row)) = rows.find(|(_, row)| row.model_id == id) {
        return Ok((row.clone(), Some(DeploymentSlot(index))));
    }
    let model = text("litellm_model_name");
    let lookup = ProviderLookup {
        model: model.or(requested).unwrap_or(id),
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
            let group = match hidden.get(ADDITIONAL_HEADERS) {
                Some(Json::Object(extra)) => extra.get(MODEL_GROUP).cloned(),
                None
                | Some(
                    Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_),
                ) => None,
            };
            hidden.extend(chunk.hidden);
            // an adopted chunk brings its own additional_headers, and the generator still reads the group the route stamped
            if let (Some(name), Some(Json::Object(extra))) =
                (group, hidden.get_mut(ADDITIONAL_HEADERS))
            {
                extra.entry(MODEL_GROUP.to_owned()).or_insert(name);
            }
            serde_json::to_vec(&chunk.body).map_err(|error| relay_failure(&error))
        }
        None => Ok(b"[DONE]".to_vec()),
    }
}

mod tests;
