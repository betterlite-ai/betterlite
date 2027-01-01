use betterlite_sdk::router_call_contract::GenericStream;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;

use super::failure::stream_failure;
use crate::sse_data_generator::types::ItemStream;
use crate::stream_chunks::StreamItem;

// The router stream's chunks as raw bytes; a failed read ends the stream with its text
pub(super) fn stream_items(reader: Box<dyn GenericStream>) -> ItemStream {
    stream::unfold(Some(reader), |state| async move {
        let mut current = state?;
        match current.next_chunk().await {
            Ok(Some(chunk)) => Some((Ok(StreamItem::Bytes(Bytes::from(chunk))), Some(current))),
            Ok(None) => None,
            Err(error) => Some((Err(stream_failure(error.to_string())), None)),
        }
    })
    .boxed()
}
