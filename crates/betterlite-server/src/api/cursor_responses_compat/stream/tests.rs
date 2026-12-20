#![cfg(test)]

use axum::body::Bytes;
use betterlite_core::api::response_chat_dispatch::port::ResponsesEventStream as _;
use betterlite_openai::openai_base_config::Object;
use futures_util::{StreamExt as _, stream::iter};
use rstest::rstest;

use super::Events;
use crate::sse_data_generator::types::{FailureKind, FailureParam, FailureType, StreamFailure};
use crate::stream_chunks::StreamItem;
use betterlite_core::api::messages_stream_split::errors::error_status_and_message;

#[rstest]
#[case::text(StreamItem::Text(String::from("first")))]
#[case::binary(StreamItem::Bytes(Bytes::from_static(b"first")))]
#[tokio::test]
async fn event_order(#[case] item: StreamItem) {
    let hidden: Object = serde_json::from_str(r#"{"model_id":"deployment-a"}"#).unwrap();
    let failure = StreamFailure {
        message: String::from("provider unavailable"),
        error_type: FailureType::Missing,
        param: FailureParam::Null,
        status_code: Some(503),
        code: None,
        body: None,
        kind: FailureKind::Other,
    };
    let mut source = Events {
        items: iter([Ok(item), Err(failure)]).boxed(),
        hidden: hidden.clone(),
    };
    assert_eq!(source.hidden_params(), &hidden);
    assert_eq!(source.next_event().await.unwrap().unwrap(), b"first");
    let error = source.next_event().await.unwrap().unwrap_err();
    assert_eq!(
        error_status_and_message(&error),
        (503_u16, String::from("provider unavailable"))
    );
    assert!(source.next_event().await.is_none());
}
