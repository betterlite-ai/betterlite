#![cfg(test)]

use std::future::pending;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::router_completion::types::{RouterError, RouterStream};
use futures_util::FutureExt as _;

use super::{ChatSource, NativeRouterChatStream, close_chat, next_json};

struct ChatFallback {
    delivered: bool,
    closed: Arc<AtomicUsize>,
}

#[async_trait]
impl RouterStream for ChatFallback {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        if self.delivered {
            return pending().await;
        }
        self.delivered = true;
        Ok(Some(Json::Text(String::from("reply"))))
    }

    async fn close(&mut self) {
        self.closed.fetch_add(1, Ordering::SeqCst);
    }

    fn hidden_params(&self) -> JsonObject {
        let deployment = if self.delivered { "second" } else { "first" };
        JsonObject::from([(String::from("model_id"), Json::Text(deployment.to_owned()))])
    }
}

#[tokio::test]
async fn stream_close_interrupts_chat_read_and_keeps_last_hidden_params() {
    let closed = Arc::new(AtomicUsize::new(0));
    let source = ChatFallback {
        delivered: false,
        closed: Arc::clone(&closed),
    };
    let stream = NativeRouterChatStream::from(ChatSource::Async(Box::new(source)));
    assert_eq!(stream.hidden_params().unwrap(), r#"{"model_id":"first"}"#);
    let response = next_json(&stream.source, &stream.hidden, &stream.cancel)
        .await
        .unwrap();
    assert_eq!(response, Some(Json::Text(String::from("reply"))));
    let mut stalled = pin!(next_json(&stream.source, &stream.hidden, &stream.cancel));
    assert!(stalled.as_mut().now_or_never().is_none());
    assert_eq!(stream.hidden_params().unwrap(), r#"{"model_id":"second"}"#);
    let mut closing = pin!(close_chat(&stream.source, &stream.cancel));
    assert!(closing.as_mut().now_or_never().is_none());
    assert_eq!(stalled.as_mut().now_or_never().unwrap().unwrap(), None);
    closing.as_mut().now_or_never().unwrap();
    close_chat(&stream.source, &stream.cancel).await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    assert_eq!(stream.hidden_params().unwrap(), r#"{"model_id":"second"}"#);
    assert_eq!(
        next_json(&stream.source, &stream.hidden, &stream.cancel)
            .await
            .unwrap(),
        None
    );
}
