use async_trait::async_trait;
use betterlite_error::error::TaxonomyError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::stream::chunk::Chunk;
use betterlite_router::chat_stream_fallback::adoption::StreamItem;
use betterlite_router::chat_stream_fallback::ports::{DeploymentHold, StreamFailure};
use betterlite_sdk::router_completion::types::{DeploymentSlot, RouterError, RouterStream};
use futures_util::{
    StreamExt as _,
    stream::{self, BoxStream},
};
use opentelemetry::Context;
use std::sync::{Mutex, PoisonError};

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

// A failed read, with the status the provider sent before exception_type mapped it: _handle_stream_fallback_error checks both
#[derive(Debug)]
pub struct ChunkError {
    // boxed like RouterError's own large fields, for result_large_err's 128-byte limit
    pub error: Box<RouterError>,
    pub original_status: Option<u16>,
}

impl From<RouterError> for ChunkError {
    fn from(error: RouterError) -> Self {
        Self {
            error: Box::new(error),
            original_status: None,
        }
    }
}

pub type Chunks = BoxStream<'static, Result<Json, ChunkError>>;

// A single attempt owns the upstream iterator while the SDK passes its JSON metadata to the wrapper.
#[derive(Default)]
pub struct Live(pub Mutex<Option<Chunks>>);

#[must_use]
pub fn stream_items(response: Json, context: &Context) -> Chunks {
    if let Some(slot) = context.get::<Live>()
        && let Some(items) = slot.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    {
        return items;
    }
    let stored = match response {
        Json::List(chunks) => chunks,
        single @ (Json::Null
        | Json::Bool(_)
        | Json::Number(_)
        | Json::Text(_)
        | Json::Object(_)) => vec![single],
    };
    stream::iter(stored.into_iter().map(Ok)).boxed()
}

#[must_use]
pub fn parse_error(cause: serde_json::Error) -> RouterError {
    let failure = TaxonomyError::Parse {
        provider: "chat".to_owned(),
        model: None,
        cause,
    };
    RouterError::from(failure.classify())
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
    let chunk = serde_json::from_str::<Chunk>(&text).map_err(parse_error)?;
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
