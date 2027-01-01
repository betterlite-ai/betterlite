#![cfg(test)]

use betterlite_models::model_registration::JsonObject;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;

use betterlite_openai::openai_base_config::Object as JsonMap;

use super::{event, stream_deployment};
use crate::app::inference::router_routing::failure::stream_failure;
use crate::routes::chat::prompt_execution::chat_state;
use crate::routes::chat::tests::router_calls::{booted, config, deployment};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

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
    let (picked, row) = stream_deployment(&state, &server, &params, None).unwrap();
    assert_eq!(picked.model_id, id);
    assert_eq!(row.map(|found| found.0), slot);
}

#[tokio::test]
async fn routed_events_keep_data_errors_and_end_of_stream() {
    let mut items = stream::iter([
        Ok(StreamItem::Bytes(Bytes::from_static(br#"{"id":"one"}"#))),
        Ok(StreamItem::Text("text".to_owned())),
        Err(stream_failure("read broke".to_owned())),
    ])
    .boxed();
    let mut hidden = JsonObject::new();
    assert_eq!(
        event(&mut items, &mut hidden).await.unwrap(),
        br#"{"id":"one"}"#
    );
    assert_eq!(event(&mut items, &mut hidden).await.unwrap(), b"text");
    let failure = event(&mut items, &mut hidden).await.unwrap_err();
    assert_eq!(failure.message, "read broke");
    assert_eq!(event(&mut items, &mut hidden).await.unwrap(), b"[DONE]");
}

#[tokio::test]
async fn routed_event_adopts_fallback_metadata_without_serializing_it() {
    let mut hidden: JsonObject = serde_json::from_str(r#"{"model_id":"primary"}"#).unwrap();
    let adopted: JsonObject = serde_json::from_str(
        r#"{"model_id":"backup","additional_headers":{"x-litellm-attempted-fallbacks":1}}"#,
    )
    .unwrap();
    let item = StreamItem::Chunk(StreamChunk {
        kind: ChunkKind::ModelStream,
        body: serde_json::from_str(r#"{"id":"next"}"#).unwrap(),
        hidden: adopted.clone(),
    });
    let mut items = stream::iter([Ok(item)]).boxed();
    let data = event(&mut items, &mut hidden).await.unwrap();
    assert_eq!(hidden, adopted);
    assert_eq!(data, br#"{"id":"next"}"#);
}
