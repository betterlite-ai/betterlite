use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::api::copilot_responses::stream::StreamItemIds;
use crate::api::responses_stream_driver::source::{PayloadSource, SourceFailure};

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

#[cfg(test)]
mod tests {
    use betterlite_models::decisions::Json;
    use indexmap::IndexMap;

    use super::ItemIdSource;
    use crate::api::copilot_responses::stream::StreamItemIds;
    use crate::api::responses_stream_driver::source::{PayloadSource, PrefetchedSource};

    #[tokio::test]
    async fn a_stream_chunk_takes_the_anchor_its_first_event_registered() {
        let added =
            br#"{"type":"response.output_item.added","output_index":0,"item":{"id":"anchor"}}"#
                .to_vec();
        let delta =
            br#"{"type":"response.output_text.delta","output_index":0,"item_id":"foreign"}"#
                .to_vec();
        let text = b"upstream text".to_vec();
        let mut source = ItemIdSource {
            inner: Box::new(PrefetchedSource::new(vec![
                Ok(added),
                Ok(delta),
                Ok(text.clone()),
            ])),
            ids: StreamItemIds::default(),
        };
        source
            .next_payload()
            .await
            .expect("the added event")
            .expect("a payload");
        let delta = source
            .next_payload()
            .await
            .expect("the delta")
            .expect("a payload");
        let delta: IndexMap<String, Json> =
            serde_json::from_slice(&delta).expect("the delta parses");
        assert_eq!(
            delta.get("item_id"),
            Some(&Json::Text(String::from("anchor")))
        );
        let text = source
            .next_payload()
            .await
            .expect("the text")
            .expect("a payload");
        assert_eq!(text, b"upstream text".to_vec());
        assert!(source.next_payload().await.is_none());
    }
}
