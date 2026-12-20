#![cfg(test)]

use axum::body::Bytes;
use betterlite_core::api::response_chat_dispatch::port::ResponsesEventStream as _;
use betterlite_openai::openai_base_config::Object;
use futures_util::{StreamExt as _, stream::iter};
use rstest::rstest;

use super::{CursorGenerator, Events, Translation, translate};
use crate::api::cursor_responses_compat::tests::{captured, server};
use crate::app::inference::stream_generator::stream_generator;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, StreamFailure, StreamSource,
};
use crate::state::ServerState;
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_stream_split::errors::error_status_and_message;
use betterlite_core::api::response_chat_dispatch::input::StreamStamps;
use betterlite_error::facts::ErrorCode;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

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
        context: context(&server("gpt-4o", "http://127.0.0.1:1", "")),
        failure: Arc::new(Mutex::new(None)),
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

fn context(state: &ServerState) -> Translation {
    Translation {
        model: "gpt-4o".to_owned(),
        provider: "openai".to_owned(),
        executor: Arc::clone(&state.executor),
    }
}

fn event(raw: &str) -> StreamItem {
    StreamItem::Chunk(StreamChunk {
        kind: ChunkKind::Event,
        body: serde_json::from_str(raw).unwrap(),
        hidden: JsonObject::new(),
    })
}

async fn translated_failure(
    state: &ServerState,
    item: Result<StreamItem, StreamFailure>,
) -> StreamFailure {
    let items = iter([
        item,
        Ok(event(
            r#"{"type":"response.output_text.delta","delta":"unexpected"}"#,
        )),
    ])
    .boxed();
    let mut translated = translate(
        items,
        context(state),
        ApiLimits::default(),
        StreamStamps::default(),
        Object::new(),
    );
    let failure = translated.next().await.unwrap().unwrap_err();
    assert!(translated.next().await.is_none());
    failure
}

async fn frame(state: Arc<ServerState>, item: Result<StreamItem, StreamFailure>) -> JsonValue {
    let body = r#"{"model":"gpt-4o","input":"hello","stream":true}"#;
    let capture = captured(&state, body).await;
    let generator = CursorGenerator {
        server: state,
        stamps: StreamStamps::default(),
        limits: ApiLimits::default(),
        capture,
        factory: |server, cleanup| Box::pin(stream_generator(server, cleanup, None)),
        now: SystemTime::now,
    };
    let mut frames = generator.generate(GeneratorInput {
        response: StreamSource {
            items: iter([item]).boxed(),
            hidden: JsonObject::new(),
            snapshot: None,
        },
        key: (),
        request_data: serde_json::from_str(body).unwrap(),
        request: None,
        responses_stream_errors: true,
    });
    let bytes = frames.next().await.unwrap().unwrap();
    assert!(frames.next().await.is_none());
    let payload = bytes.strip_prefix(b"data: ").unwrap();
    serde_json::from_slice(payload).unwrap()
}

#[rstest]
#[case::rate(
    r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#,
    429,
    None
)]
#[case::failed(r#"{"type":"response.failed","response":{"error":{"code":"insufficient_quota","message":"quota"}}}"#,429,None)]
#[case::bad_request(r#"{"type":"response.failed","response":{"error":{"type":"invalid_request_error","code":"invalid_prompt","message":"bad prompt"}}}"#,400,Some("invalid_request_error"))]
#[case::empty(r#"{"type":"response.failed","response":{}}"#, 500, None)]
#[tokio::test]
async fn error_event(#[case] source: &str, #[case] status: u16, #[case] kind: Option<&str>) {
    let state = server("gpt-4o", "http://127.0.0.1:1", "");
    let item = event(source);
    let failure = translated_failure(&state, Ok(item.clone())).await;
    assert_eq!(failure.status_code, Some(status));
    assert_eq!(
        failure.error_type,
        kind.map_or(FailureType::Null, |value| FailureType::Text(
            value.to_owned()
        ))
    );
    assert_eq!(failure.param, FailureParam::Null);
    if status == 429 {
        assert!(
            failure
                .message
                .starts_with("litellm.MidStreamFallbackError: ")
        );
    }
    let data = frame(state, Ok(item)).await;
    assert_eq!(
        data.pointer("/error/code").unwrap(),
        &JsonValue::String(status.to_string())
    );
    assert_eq!(
        data.pointer("/error/type").unwrap(),
        &serde_json::to_value(kind).unwrap()
    );
    assert_eq!(data.pointer("/error/param").unwrap(), &JsonValue::Null);
}

#[rstest]
#[case::typed(FailureType::Text("bad_data".to_owned()),FailureParam::Text("tools".to_owned()),r#"{"type":"bad_data","param":"tools"}"#)]
#[case::missing(
    FailureType::Missing,
    FailureParam::Missing,
    r#"{"type":"None","param":"None"}"#
)]
#[case::connection(
    FailureType::Missing,
    FailureParam::Null,
    r#"{"type":null,"param":null}"#
)]
#[case::null(FailureType::Null, FailureParam::Null, r#"{"type":null,"param":null}"#)]
#[tokio::test]
async fn upstream_failure(
    #[case] error_type: FailureType,
    #[case] param: FailureParam,
    #[case] expected: &str,
) {
    let state = server("gpt-4o", "http://127.0.0.1:1", "");
    let failure = StreamFailure {
        message: "Responses stream ended before a terminal event".to_owned(),
        error_type,
        param,
        status_code: Some(500),
        code: Some(Box::new(ErrorCode::Text("closed".to_owned()))),
        body: Some(Box::new(Json::Text("provider body".to_owned()))),
        kind: FailureKind::Other,
    };
    let translated = translated_failure(&state, Err(failure.clone())).await;
    let mut preserved = failure.clone();
    if preserved.param == FailureParam::Null {
        preserved.error_type = FailureType::Null;
    }
    assert_eq!(translated, preserved);
    let data = frame(state, Err(failure)).await;
    let fields: JsonValue = serde_json::from_str(expected).unwrap();
    assert_eq!(data.pointer("/error/code").unwrap(), "500");
    assert_eq!(
        data.pointer("/error/type").unwrap(),
        fields.get("type").unwrap()
    );
    assert_eq!(
        data.pointer("/error/param").unwrap(),
        fields.get("param").unwrap()
    );
}

#[tokio::test]
async fn http_failure() {
    let state = server("gpt-4o", "http://127.0.0.1:1", "");
    let failure = StreamFailure {
        message: "HTTP failure".to_owned(),
        error_type: FailureType::Missing,
        param: FailureParam::Null,
        status_code: Some(403),
        code: None,
        body: None,
        kind: FailureKind::Http,
    };
    assert_eq!(
        translated_failure(&state, Err(failure.clone())).await,
        failure
    );
}

#[tokio::test]
async fn invalid_event() {
    let state = server("gpt-4o", "http://127.0.0.1:1", "");
    let failure = translated_failure(&state, Ok(StreamItem::Text("broken".to_owned()))).await;
    assert_eq!(failure.error_type, FailureType::Missing);
    assert_eq!(failure.param, FailureParam::Missing);
    assert_eq!(failure.status_code, Some(500));
}
