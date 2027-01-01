#![cfg(test)]

use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use super::{Embedding, SyncEmbeddings};
use crate::callback_logger::hook_call::LoggingHookCall;
use crate::logging_success::payload_state::STANDARD_LOGGING_OBJECT;
use crate::spend_bodies::redaction::text_object;
use crate::sqs_logging::tests::support::payload;

fn remember(pending: &SyncEmbeddings, id: &str, stored: Json, result: &mut Json) {
    let mut kwargs = IndexMap::from([(
        STANDARD_LOGGING_OBJECT.to_owned(),
        Json::Object(IndexMap::from([
            ("litellm_call_id".to_owned(), Json::Text(id.to_owned())),
            ("response".to_owned(), stored),
        ])),
    )]);
    pending.remember(&LoggingHookCall {
        kwargs: &mut kwargs,
        result,
        call_type: "embedding",
    });
}

fn fill_pending(pending: &SyncEmbeddings) {
    let mut response = serde_json::from_str(r#"{"model":"provider","data":[]}"#).unwrap();
    for index in 0_usize..10_000 {
        remember(pending, &index.to_string(), text_object(), &mut response);
    }
}

#[test]
fn pending_results_are_bounded_and_consumed_once() {
    let pending = SyncEmbeddings::default();
    fill_pending(&pending);
    assert_eq!(pending.pending.lock().unwrap().len(), 10_000);
    let mut extra = serde_json::from_str(r#"{"model":"extra","data":[]}"#).unwrap();
    remember(&pending, "extra", text_object(), &mut extra);
    assert_eq!(pending.pending.lock().unwrap().len(), 10_000);
    let mut request = payload();
    request.litellm_call_id = Some("0".to_owned());
    assert!(pending.take(&request).is_none());
    request.litellm_call_id = Some("1".to_owned());
    assert_eq!(
        pending.take(&request).unwrap().model.as_deref(),
        Some("provider")
    );
    request.litellm_call_id = Some("extra".to_owned());
    assert_eq!(
        pending.take(&request).unwrap().model.as_deref(),
        Some("extra")
    );
    assert!(pending.take(&request).is_none());
}

#[test]
fn visible_retry_discards_a_skipped_delivery() {
    let pending = SyncEmbeddings::default();
    let mut request = payload();
    request.litellm_call_id = Some("retry".to_owned());
    let mut original = serde_json::from_str(r#"{"model":"original","data":[]}"#).unwrap();
    remember(&pending, "retry", text_object(), &mut original);
    let mut visible: Json = serde_json::from_str(r#"{"model":"visible","data":[1]}"#).unwrap();
    remember(&pending, "retry", visible.clone(), &mut visible);
    assert!(pending.take(&request).is_none());
}

#[rstest]
#[case::unavailable("null")]
#[case::marker(r#"{"text":"redacted-by-litellm"}"#)]
fn missing_result_uses_payload(#[case] source: &str) {
    let result = serde_json::from_str(source).unwrap();
    assert!(Embedding::from_result(&result).is_none());
}
