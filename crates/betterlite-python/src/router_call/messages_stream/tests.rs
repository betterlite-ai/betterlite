#![cfg(test)]

use std::future::pending;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_sdk::router_call_contract::GenericStream;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_generic::messages_stream::MessagesStream;
use futures_util::FutureExt as _;

use super::{NativeRouterMessagesStream, close_messages, next_bytes};

struct SwitchingSource {
    switched: bool,
    closes: Arc<AtomicUsize>,
}

#[async_trait]
impl GenericStream for SwitchingSource {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        if self.switched {
            return pending().await;
        }
        self.switched = true;
        Ok(Some(vec![4_u8]))
    }

    async fn close(&mut self) {
        self.closes.fetch_add(1, Ordering::SeqCst);
    }

    fn hidden_params(&self) -> HiddenParams {
        HiddenParams::from([(String::from("backup"), Json::Bool(self.switched))])
    }

    fn has_buffered_provider_output(&self) -> bool {
        !self.switched
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        Some(vec![Json::Bool(self.switched)])
    }

    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    fn model(&self) -> Option<String> {
        self.switched.then(|| String::from("backup"))
    }
}

#[tokio::test]
async fn stream_refreshes_fallback_metadata_and_cancels_pending_read() {
    let closes = Arc::new(AtomicUsize::new(0));
    let source = SwitchingSource {
        switched: false,
        closes: Arc::clone(&closes),
    };
    let stream = NativeRouterMessagesStream::from(MessagesStream::new(Box::new(source)));
    assert!(stream.has_buffered_provider_output());
    assert!(!stream.fallback_headers_adopted());
    let first = next_bytes(&stream.stream, &stream.facts, &stream.cancel)
        .await
        .unwrap();
    assert_eq!(first, Some(vec![4_u8]));
    assert!(stream.fallback_headers_adopted());
    assert!(!stream.has_buffered_provider_output());
    assert_eq!(stream.hidden_params().unwrap(), r#"{"backup":true}"#);
    assert_eq!(stream.model().as_deref(), Some("backup"));
    assert_eq!(stream.chunks_json().unwrap().as_deref(), Some("[true]"));
    assert_eq!(stream.messages_json().unwrap(), None);
    let mut read = pin!(next_bytes(&stream.stream, &stream.facts, &stream.cancel));
    assert!(read.as_mut().now_or_never().is_none());
    let mut close = pin!(close_messages(&stream.stream, &stream.cancel));
    assert!(close.as_mut().now_or_never().is_none());
    assert_eq!(read.as_mut().now_or_never().unwrap().unwrap(), None);
    close.as_mut().now_or_never().unwrap();
    close_messages(&stream.stream, &stream.cancel).await;
    assert_eq!(closes.load(Ordering::SeqCst), 1);
    assert_eq!(
        next_bytes(&stream.stream, &stream.facts, &stream.cancel)
            .await
            .unwrap(),
        None
    );
}
