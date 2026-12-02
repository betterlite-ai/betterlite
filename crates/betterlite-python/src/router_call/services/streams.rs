use std::vec::IntoIter;

use async_trait::async_trait;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::router_completion::ports::{FallbackStreamHelpers, StreamWrappers};
use betterlite_sdk::router_completion::types::{
    DeploymentSlot, PreparedHidden, RouterError, RouterStream, StreamTakeover,
};

// B311's fallback stream helpers, as far as the buffered provider answers this bridge carries need them.
pub(crate) struct RouterStreamHelpers;

impl FallbackStreamHelpers for RouterStreamHelpers {
    fn partial_usage(&self, _chunks: &[Json]) -> Option<JsonObject> {
        None
    }

    fn combine_usage(
        &self,
        fallback: &JsonObject,
        _partial: &JsonObject,
    ) -> Result<JsonObject, RouterError> {
        Ok(fallback.clone())
    }

    fn has_generated_content(&self, _chunks: &[Json]) -> bool {
        false
    }

    fn prepare_hidden(&self, mut hidden: JsonObject) -> PreparedHidden {
        let headers = match hidden.shift_remove("additional_headers") {
            None | Some(Json::Null) => AdditionalHeaders::new(),
            Some(Json::Object(fields)) => fields,
            Some(other) => {
                hidden.insert(String::from("additional_headers"), other);
                AdditionalHeaders::new()
            }
        };
        PreparedHidden { hidden, headers }
    }

    fn adopted_hidden(&self, _prepared: &PreparedHidden) -> Option<(JsonObject, JsonObject)> {
        None
    }

    fn apply_to_item(&self, item: &mut Json, prepared: &PreparedHidden) {
        let Json::Object(fields) = item else {
            return;
        };
        let hidden = fields
            .entry(String::from("_hidden_params"))
            .or_insert_with(|| Json::Object(JsonObject::new()));
        if let Json::Object(existing) = hidden {
            for (key, value) in &prepared.hidden {
                existing.insert(key.clone(), value.clone());
            }
        }
    }
}

// B311's async stream wrapper over the chunks the SDK already buffered.
pub(crate) struct BufferedStreams;

impl StreamWrappers for BufferedStreams {
    fn wrap(&self, takeover: Box<StreamTakeover>) -> Box<dyn RouterStream> {
        let StreamTakeover {
            stream,
            hidden,
            slot,
            ..
        } = *takeover;
        let chunks = match stream.model_response {
            Json::List(items) => items,
            single @ (Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::Text(_)
            | Json::Object(_)) => vec![single],
        };
        Box::new(BufferedRouterStream {
            chunks: chunks.into_iter(),
            hidden,
            slot,
        })
    }
}

struct BufferedRouterStream {
    chunks: IntoIter<Json>,
    hidden: JsonObject,
    slot: Option<Box<dyn DeploymentSlot>>,
}

impl BufferedRouterStream {
    fn release(&mut self) {
        if let Some(slot) = self.slot.take() {
            slot.release();
        }
    }
}

#[async_trait]
impl RouterStream for BufferedRouterStream {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        let next = self.chunks.next();
        if next.is_none() {
            self.release();
        }
        Ok(next)
    }

    async fn close(&mut self) {
        self.chunks = Vec::new().into_iter();
        self.release();
    }

    fn hidden_params(&self) -> JsonObject {
        self.hidden.clone()
    }
}

impl Drop for BufferedRouterStream {
    fn drop(&mut self) {
        self.release();
    }
}
