use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::stream::chunk::Chunk;
use betterlite_router::chat_stream_fallback::adoption::StreamItem;
use betterlite_router::chat_stream_fallback::ports::{DeploymentHold, StreamFailure};
use betterlite_sdk::router_completion::types::{DeploymentSlot, RouterError, RouterStream};

use crate::router_source::NoRouter;

pub(super) struct SlotHold(pub(super) Box<dyn DeploymentSlot>);

impl DeploymentHold for SlotHold {
    fn release(self: Box<Self>) {
        let Self(held) = *self;
        held.release();
    }
}

pub(super) struct MissingStream {
    pub(super) hidden: JsonObject,
    pub(super) slot: Option<Box<dyn DeploymentSlot>>,
}

impl MissingStream {
    fn release(&mut self) {
        if let Some(held) = self.slot.take() {
            held.release();
        }
    }
}

#[async_trait]
impl RouterStream for MissingStream {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        self.release();
        Err(RouterError::from(NoRouter))
    }

    async fn close(&mut self) {
        self.release();
    }

    fn hidden_params(&self) -> JsonObject {
        self.hidden.clone()
    }
}

pub(super) fn router_failure(error: RouterError) -> StreamFailure {
    let RouterError {
        class, original, ..
    } = error;
    StreamFailure {
        class,
        original: original.map(|inner| *inner),
    }
}

// the chunks a ChatStream's model_response holds: its list, or the one value it is
#[must_use]
pub fn stream_items(response: Json) -> Vec<Json> {
    match response {
        Json::List(chunks) => chunks,
        single @ (Json::Null
        | Json::Bool(_)
        | Json::Number(_)
        | Json::Text(_)
        | Json::Object(_)) => vec![single],
    }
}

pub(super) fn parse_item(mut raw: Json) -> Result<StreamItem, RouterError> {
    let hidden = if let Json::Object(fields) = &mut raw {
        match fields.shift_remove("_hidden_params") {
            Some(Json::Object(hidden)) => Some(hidden),
            Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
            | None => None,
        }
    } else {
        None
    };
    let text = serde_json::to_string(&raw)?;
    let chunk = serde_json::from_str::<Chunk>(&text)?;
    Ok(StreamItem { chunk, hidden })
}

pub(super) fn chunk_to_json(item: StreamItem) -> Result<Json, RouterError> {
    let text = serde_json::to_string(&item.chunk)?;
    let mut value = serde_json::from_str::<Json>(&text)?;
    if let Some(hidden) = item.hidden
        && let Json::Object(fields) = &mut value
    {
        fields.insert(String::from("_hidden_params"), Json::Object(hidden));
    }
    Ok(value)
}
