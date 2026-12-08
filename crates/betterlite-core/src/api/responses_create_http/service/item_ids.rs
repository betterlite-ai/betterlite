use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::api::copilot_responses::stream::StreamItemIds;
use crate::api::responses_stream_driver::source::{PayloadSource, SourceFailure};

mod tests;

// LiteLLM's Copilot config normalizes every parsed stream chunk before it becomes an event
pub(super) struct ItemIdSource {
    pub(super) inner: Box<dyn PayloadSource>,
    pub(super) ids: StreamItemIds,
}

impl ItemIdSource {
    // a chunk that does not parse as a JSON object reaches the client as the upstream sent it
    fn normalize(&mut self, payload: Vec<u8>) -> Vec<u8> {
        let Ok(chunk) = serde_json::from_slice::<IndexMap<String, Json>>(&payload) else {
            return payload;
        };
        let normalized = self.ids.normalize(chunk);
        match serde_json::to_vec(&normalized) {
            Ok(bytes) => bytes,
            Err(_failure) => payload,
        }
    }
}

#[async_trait]
impl PayloadSource for ItemIdSource {
    async fn next_payload(&mut self) -> Option<Result<Vec<u8>, SourceFailure>> {
        let payload = self.inner.next_payload().await?;
        Some(payload.map(|bytes| self.normalize(bytes)))
    }
}
