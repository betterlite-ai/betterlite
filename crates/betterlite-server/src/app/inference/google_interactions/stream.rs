use std::sync::PoisonError;

use async_trait::async_trait;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::router_call_contract::{GenericStream, error::GenericError};
use bytes::Bytes;

use crate::api::interaction_routes::reply::FailureSlot;
use crate::app::inference::google_sdk_call::executors::SourceStream;
use crate::stream_chunks::frames::sse_data_frame;
use crate::stream_chunks::serialize::serialize_chunk;
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

pub(super) fn framed(item: StreamItem) -> StreamItem {
    match item {
        StreamItem::Chunk(chunk) => {
            StreamItem::Bytes(Bytes::from(sse_data_frame(&serialize_chunk(&chunk))))
        }
        StreamItem::Bytes(_) | StreamItem::Text(_) => item,
    }
}

pub(super) fn reparsed(item: StreamItem) -> StreamItem {
    let StreamItem::Bytes(frame) = &item else {
        return item;
    };
    let Some(data) = frame.strip_prefix(b"data: ") else {
        return item;
    };
    serde_json::from_slice::<JsonObject>(data).map_or(item, |body| {
        StreamItem::Chunk(StreamChunk {
            body,
            kind: ChunkKind::Event,
            hidden: JsonObject::new(),
        })
    })
}

pub(crate) struct InteractionStream {
    pub(super) source: SourceStream,
    pub(super) class: FailureSlot,
}

#[async_trait]
impl GenericStream for InteractionStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        match self.source.next_chunk().await {
            Ok(chunk) => Ok(chunk),
            Err(error) => {
                let raised = self
                    .class
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                Err(raised.map_or(error, GenericError::from))
            }
        }
    }

    async fn close(&mut self) {
        self.source.close().await;
    }

    fn hidden_params(&self) -> HiddenParams {
        self.source.hidden_params()
    }

    fn has_buffered_provider_output(&self) -> bool {
        self.source.has_buffered_provider_output()
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        self.source.chunks()
    }

    fn messages(&self) -> Option<Vec<Json>> {
        self.source.messages()
    }

    fn model(&self) -> Option<String> {
        self.source.model()
    }
}
