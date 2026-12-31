#![cfg(test)]

use betterlite_config::sections::settings::JsonValue;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;

use betterlite_openai::openai_base_config::Object as JsonMap;

use super::{error_event, event_text, sse_frames, stream_deployment};
use crate::app::inference::router_routing::failure::stream_failure;
use crate::routes::chat::prompt_execution::chat_state;
use crate::routes::chat::tests::router_calls::{booted, config, deployment};
use crate::stream_chunks::StreamItem;

// the slot is the startup row whose id the router's hidden params name; a deployment added after startup has none
#[rstest]
#[case::second_row(r#"{"model_id":"primary-id"}"#, "primary-id", Some(1_usize))]
#[case::first_row(r#"{"model_id":"other-id"}"#, "other-id", Some(0_usize))]
#[case::added_later(
    r#"{"model_id":"late-id","litellm_model_name":"openai/late-model"}"#,
    "late-id",
    None
)]
#[tokio::test]
async fn stream_deployment_reuses_the_answering_startup_row(
    #[case] hidden: &str,
    #[case] id: &str,
    #[case] slot: Option<usize>,
) {
    let source = format!(
        "model_list:\n{}{}",
        deployment("other", "other-id", "127.0.0.1:9"),
        deployment("primary", "primary-id", "127.0.0.1:9")
    );
    let (_app, server) = booted(&config(&source)).await;
    let state = chat_state(&server).unwrap();
    let params: JsonMap = serde_json::from_str(hidden).unwrap();
    let (picked, row) = stream_deployment(&state, &server, &params).unwrap();
    assert_eq!(picked.model_id, id);
    assert_eq!(row.map(|found| found.0), slot);
}

fn error_fields(event: &str) -> JsonValue {
    let parsed: JsonValue = serde_json::from_str(event).unwrap();
    parsed["error"].clone()
}

#[rstest]
#[case::with_a_status(Some(429_u16), Some("429"))]
#[case::without_a_status(None, None)]
fn error_event_carries_the_status_as_its_code(
    #[case] status: Option<u16>,
    #[case] code: Option<&str>,
) {
    let fields = error_fields(&error_event("upstream broke", status));
    assert_eq!(fields["message"], "upstream broke");
    assert_eq!(fields.get("code").and_then(JsonValue::as_str), code);
}

#[test]
fn event_text_reads_each_item_shape() {
    let bytes = StreamItem::Bytes(Bytes::from_static(br#"{"id":"b"}"#));
    assert_eq!(event_text(Ok(bytes)), r#"{"id":"b"}"#);
    assert_eq!(event_text(Ok(StreamItem::Text("t".to_owned()))), "t");
    let failed = event_text(Err(stream_failure("read broke".to_owned())));
    let fields = error_fields(&failed);
    assert_eq!(fields["message"], "read broke");
    assert_eq!(fields.get("code"), None);
}

#[tokio::test]
async fn sse_frames_frame_each_item_then_done() {
    let items = stream::iter([
        Ok(StreamItem::Bytes(Bytes::from_static(br#"{"id":"one"}"#))),
        Err(stream_failure("read broke".to_owned())),
    ])
    .boxed();
    let frames: Vec<Vec<u8>> = sse_frames(items)
        .map(|frame| frame.unwrap())
        .collect()
        .await;
    let text: Vec<String> = frames
        .into_iter()
        .map(|frame| String::from_utf8(frame).unwrap())
        .collect();
    assert_eq!(text.len(), 3_usize);
    assert_eq!(text[0], "data: {\"id\":\"one\"}\n\n");
    let failed = text[1].strip_prefix("data: ").unwrap().trim_end();
    assert_eq!(error_fields(failed)["message"], "read broke");
    assert_eq!(text[2], "data: [DONE]\n\n");
}
