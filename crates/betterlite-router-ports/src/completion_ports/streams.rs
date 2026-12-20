use std::sync::Arc;

use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::response::ChatUsage;
use betterlite_openai::stream::chunk::Chunk;
use betterlite_router::chat_stream_fallback::adoption;
use betterlite_router::chat_stream_fallback::adoption::PreparedHidden as RouterPrepared;
use betterlite_router::chat_stream_fallback::usage::{combine, partial_usage};
use betterlite_sdk::router_completion::ports::{
    FallbackRuns, FallbackStreamHelpers, StreamWrappers,
};
use betterlite_sdk::router_completion::types::{
    PreparedHidden, RouterError, RouterStream, StreamTakeover,
};

use super::errors::current;
use super::stream_wrapper;
use crate::router_source::RouterSource;

// B311's stream wrapper: the primary stream owns its deployment slot until the fallbacks hand it over.
pub struct StreamsAdapter {
    source: Arc<dyn RouterSource>,
    fallbacks: Arc<dyn FallbackRuns>,
}

impl StreamsAdapter {
    #[must_use]
    pub fn new(source: Arc<dyn RouterSource>, fallbacks: Arc<dyn FallbackRuns>) -> Self {
        Self { source, fallbacks }
    }
}

impl StreamWrappers for StreamsAdapter {
    fn wrap(&self, takeover: Box<StreamTakeover>) -> Box<dyn RouterStream> {
        stream_wrapper::wrap(self.source.as_ref(), &self.fallbacks, *takeover)
    }
}

// B311's fallback stream helpers, read from the router on every call.
pub struct StreamHelpersAdapter {
    source: Arc<dyn RouterSource>,
}

impl StreamHelpersAdapter {
    #[must_use]
    pub fn new(source: Arc<dyn RouterSource>) -> Self {
        Self { source }
    }

    fn chunks(raw: &[Json]) -> Option<Vec<Chunk>> {
        let mut parsed = Vec::with_capacity(raw.len());
        for chunk in raw {
            let text = serde_json::to_string(chunk).ok()?;
            parsed.push(serde_json::from_str::<Chunk>(&text).ok()?);
        }
        Some(parsed)
    }

    fn usage_object(usage: &ChatUsage) -> Option<JsonObject> {
        let text = serde_json::to_string(usage).ok()?;
        if let Json::Object(fields) = serde_json::from_str::<Json>(&text).ok()? {
            Some(fields)
        } else {
            None
        }
    }

    fn parse_usage(value: &JsonObject) -> Result<ChatUsage, RouterError> {
        let text = serde_json::to_string(value)?;
        let parsed: ChatUsage = serde_json::from_str(&text)?;
        Ok(parsed)
    }

    fn router_prepared(prepared: &PreparedHidden) -> RouterPrepared {
        RouterPrepared {
            hidden: prepared.hidden.clone(),
            headers: prepared.headers.clone(),
        }
    }
}

struct ItemHidden(Option<JsonObject>);

impl AsMut<Option<JsonObject>> for ItemHidden {
    fn as_mut(&mut self) -> &mut Option<JsonObject> {
        &mut self.0
    }
}

impl FallbackStreamHelpers for StreamHelpersAdapter {
    fn partial_usage(&self, chunks: &[Json]) -> Option<JsonObject> {
        if current(self.source.as_ref()).is_err() {
            return None;
        }
        let parsed = Self::chunks(chunks)?;
        Self::usage_object(&partial_usage(&parsed)?)
    }

    fn combine_usage(
        &self,
        fallback: &JsonObject,
        partial: &JsonObject,
    ) -> Result<JsonObject, RouterError> {
        let _router = current(self.source.as_ref())?;
        let combined = combine(&Self::parse_usage(fallback)?, &Self::parse_usage(partial)?)
            .map_err(|error| RouterError::from(error.to_string()))?;
        Self::usage_object(&combined)
            .ok_or_else(|| RouterError::from("the combined usage is not an object"))
    }

    fn has_generated_content(&self, chunks: &[Json]) -> bool {
        if current(self.source.as_ref()).is_err() {
            return false;
        }
        let Some(parsed) = Self::chunks(chunks) else {
            return false;
        };
        adoption::chunks_have_generated_content(&parsed)
    }

    fn prepare_hidden(&self, hidden: JsonObject) -> PreparedHidden {
        if current(self.source.as_ref()).is_err() {
            return PreparedHidden {
                hidden: JsonObject::new(),
                headers: AdditionalHeaders::new(),
            };
        }
        let prepared = adoption::prepare(hidden);
        PreparedHidden {
            hidden: prepared.hidden,
            headers: prepared.headers,
        }
    }

    fn adopted_hidden(&self, prepared: &PreparedHidden) -> Option<(JsonObject, JsonObject)> {
        if current(self.source.as_ref()).is_err() {
            return None;
        }
        adoption::adopted(&Self::router_prepared(prepared))
    }

    fn apply_to_item(&self, item: &mut Json, prepared: &PreparedHidden) {
        if current(self.source.as_ref()).is_err() {
            return;
        }
        let Json::Object(fields) = item else {
            return;
        };
        let Some(Json::Object(hidden)) = fields.get("_hidden_params").cloned() else {
            return;
        };
        let mut slot = ItemHidden(Some(hidden));
        adoption::apply_to_item(&mut slot, &Self::router_prepared(prepared));
        if let Some(merged) = slot.0 {
            fields.insert(String::from("_hidden_params"), Json::Object(merged));
        }
    }
}
