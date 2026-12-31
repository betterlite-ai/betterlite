use async_trait::async_trait;
use betterlite_core::message_utilities::response_streams::StreamError;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_sdk::router_call_contract::GenericStream;
use betterlite_sdk::router_call_contract::error::GenericError;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};

use super::failed;

pub(super) struct TextChunks {
    pub(super) body: BoxStream<'static, Result<Json, StreamError>>,
    pub(super) hidden: HiddenParams,
    pub(super) model: Option<String>,
}

#[async_trait]
impl GenericStream for TextChunks {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let Some(item) = self.body.next().await else {
            return Ok(None);
        };
        let chunk = item.map_err(|error| failed(500, &error.to_string()))?;
        serde_json::to_vec(&chunk)
            .map(Some)
            .map_err(|error| failed(500, &error.to_string()))
    }

    async fn close(&mut self) {
        self.body = stream::empty().boxed();
    }
    fn hidden_params(&self) -> HiddenParams {
        self.hidden.clone()
    }
    fn has_buffered_provider_output(&self) -> bool {
        false
    }
    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }
    fn messages(&self) -> Option<Vec<Json>> {
        None
    }
    fn model(&self) -> Option<String> {
        self.model.clone()
    }
}
