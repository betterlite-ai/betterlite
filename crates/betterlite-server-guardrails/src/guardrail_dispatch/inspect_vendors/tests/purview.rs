use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::purview_dlp_evaluation::user_id_blocking::{
    NO_IDENTITY_ERROR, UNTRUSTED_IDENTITY_ERROR,
};
use futures_util::FutureExt as _;
use tokio::sync::mpsc;

use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::ports::CallerToolCalls as _;
use crate::guardrail_dispatch::stream::{StreamCall, VendorStream};
use crate::guardrail_dispatch::tests::NoAssembly;
use crate::guardrail_dispatch::tests::test_ports::{
    keyed_store, store_lookup_call, tool_output_request,
};

use super::fixtures;
use super::test_ports::key;
use super::vendor_support::{
    CHAT_DATA, LOGGING_KWARGS, LOGGING_RESULT, PURVIEW_BLOCKING, PURVIEW_PASSING, chunk_items,
    detail_text, http_failure, object, purview_live, run_stream, scan, scans, value,
};

#[tokio::test]
async fn inspect_purview_pre_call_blocks_with_trusted_key_identity() {
    let fixture = fixtures::serve_purview(200, PURVIEW_BLOCKING).await;
    let live = purview_live(&fixture.base, keyed_store());
    let mut data = object(r#"{"model":"gpt","messages":[{"role":"user","content":"secret"}]}"#);
    let result = live
        .pre_call(&key(r#"{"user_id":"user-1"}"#), &mut data, "completion")
        .await;
    let (block_status, block_detail) = http_failure(result);
    assert_eq!(block_status, 400);
    assert_eq!(
        detail_text(&block_detail, "error"),
        Some("Microsoft Purview DLP: Content blocked by policy")
    );
    assert_eq!(detail_text(&block_detail, "activity"), Some("uploadText"));
    assert_eq!(scans(&fixture), vec![scan("uploadText", "secret")]);
}

#[tokio::test]
async fn inspect_purview_caller_view_pre_call_scans_only_the_callers_replayed_call() {
    let fixture = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let port = keyed_store();
    let key_a = key(r#"{"user_id":"user-1","api_key":"sk-a"}"#);
    let key_b = key(r#"{"user_id":"user-1","api_key":"sk-b"}"#);
    store_lookup_call(&port.for_key(Some(&key_a)));
    let live = purview_live(&fixture.base, port);
    let mut for_a = tool_output_request();
    live.pre_call(&key_a, &mut for_a, "aresponses")
        .await
        .unwrap();
    let mut for_b = tool_output_request();
    live.pre_call(&key_b, &mut for_b, "aresponses")
        .await
        .unwrap();
    assert_eq!(
        scans(&fixture),
        vec![
            scan("uploadText", "{\"city\":\"Paris\"}\n\nthe tool output"),
            scan("uploadText", "the tool output"),
        ]
    );
}

#[tokio::test]
async fn inspect_purview_pre_call_allows_clean_prompt() {
    let fixture = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let live = purview_live(&fixture.base, keyed_store());
    let mut data = object(CHAT_DATA);
    let before = data.clone();
    let outcome = live
        .pre_call(&key(r#"{"user_id":"user-1"}"#), &mut data, "completion")
        .await
        .unwrap();
    let PreCallOutcome::Data(returned) = outcome else {
        panic!("purview pre_call did not return the request data");
    };
    assert_eq!(returned.get("messages"), before.get("messages"));
    assert_eq!(scans(&fixture), vec![scan("uploadText", "hello")]);
}

#[tokio::test]
async fn inspect_purview_pre_call_rejects_untrusted_identity() {
    let fixture = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let live = purview_live(&fixture.base, keyed_store());
    let hinted = object(
        r#"{"model":"gpt","messages":[{"role":"user","content":"hello"}],"metadata":{"user_api_key_user_id":"user-1"}}"#,
    );
    let mut untrusted_data = hinted.clone();
    let untrusted = live
        .pre_call(
            &key(r#"{"end_user_id":"end-user-1"}"#),
            &mut untrusted_data,
            "completion",
        )
        .await;
    let (untrusted_status, untrusted_detail) = http_failure(untrusted);
    assert_eq!(untrusted_status, 400);
    assert_eq!(
        detail_text(&untrusted_detail, "error"),
        Some(UNTRUSTED_IDENTITY_ERROR)
    );
    assert!(untrusted_detail.get("activity").is_none());

    let mut anonymous_data = hinted;
    let anonymous = live
        .pre_call(&key("{}"), &mut anonymous_data, "completion")
        .await;
    let (anonymous_status, anonymous_detail) = http_failure(anonymous);
    assert_eq!(anonymous_status, 400);
    assert_eq!(
        detail_text(&anonymous_detail, "error"),
        Some(UNTRUSTED_IDENTITY_ERROR)
    );
    assert!(scans(&fixture).is_empty());
}

#[tokio::test]
async fn inspect_purview_pre_call_rejects_missing_identity() {
    let fixture = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let live = purview_live(&fixture.base, keyed_store());
    let mut missing_data = object(CHAT_DATA);
    let missing = live
        .pre_call(&key("{}"), &mut missing_data, "completion")
        .await;
    let (missing_status, missing_detail) = http_failure(missing);
    assert_eq!(missing_status, 400);
    assert_eq!(
        detail_text(&missing_detail, "error"),
        Some(NO_IDENTITY_ERROR)
    );
    assert!(scans(&fixture).is_empty());
}

#[tokio::test]
async fn inspect_purview_streaming_blocks_flagged_output() {
    let fixture = fixtures::serve_purview(200, PURVIEW_BLOCKING).await;
    let live = purview_live(&fixture.base, keyed_store());
    let stream_key = BTreeMap::from([(
        "user_id".to_owned(),
        GuardrailValue::Text("user-1".to_owned()),
    )]);
    let mut data = object(r#"{"model":"gpt","messages":[{"role":"user","content":"hi"}]}"#);
    let (outcome, collected) = run_stream(&live, &stream_key, &mut data, chunk_items()).await;
    let (stream_status, stream_detail) = http_failure(outcome);
    assert_eq!(stream_status, 400);
    assert_eq!(
        detail_text(&stream_detail, "error"),
        Some("Microsoft Purview DLP: Content blocked by policy")
    );
    assert_eq!(
        detail_text(&stream_detail, "activity"),
        Some("downloadText")
    );
    assert!(collected.is_empty());
    assert_eq!(scans(&fixture), vec![scan("downloadText", "hello")]);
}

#[tokio::test]
async fn inspect_purview_streaming_allows_clean_chunks() {
    let fixture = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let live = purview_live(&fixture.base, keyed_store());
    let stream_key = BTreeMap::from([(
        "user_id".to_owned(),
        GuardrailValue::Text("user-1".to_owned()),
    )]);
    let mut data = object(r#"{"model":"gpt","messages":[{"role":"user","content":"hi"}]}"#);
    let items = chunk_items();
    let (outcome, collected) = run_stream(&live, &stream_key, &mut data, items.clone()).await;
    outcome.unwrap();
    assert_eq!(collected, items);
    assert_eq!(scans(&fixture), vec![scan("downloadText", "hello")]);
}

#[tokio::test]
async fn inspect_purview_streaming_fails_closed_on_bytes_and_missing_identity() {
    let fixture = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let live = purview_live(&fixture.base, keyed_store());
    let mut data = object(r#"{"model":"gpt","messages":[{"role":"user","content":"hi"}]}"#);
    let raw = StreamItem::Bytes(b"data: x\n\n".to_vec());
    let (missing, missing_collected) =
        run_stream(&live, &UserApiKey::new(), &mut data, vec![raw.clone()]).await;
    let (missing_status, missing_detail) = http_failure(missing);
    assert_eq!(missing_status, 400);
    assert_eq!(
        detail_text(&missing_detail, "error"),
        Some(NO_IDENTITY_ERROR)
    );
    assert!(missing_collected.is_empty());
    assert!(scans(&fixture).is_empty());

    let trusted = BTreeMap::from([(
        "user_id".to_owned(),
        GuardrailValue::Text("user-1".to_owned()),
    )]);
    let (bytes_outcome, bytes_collected) = run_stream(&live, &trusted, &mut data, vec![raw]).await;
    let (bytes_status, bytes_detail) = http_failure(bytes_outcome);
    assert_eq!(bytes_status, 400);
    assert_eq!(
        detail_text(&bytes_detail, "error"),
        Some(
            "Microsoft Purview DLP: Unable to assemble streamed response for scanning; blocking response."
        )
    );
    assert!(bytes_collected.is_empty());
    assert!(scans(&fixture).is_empty());
}

#[tokio::test]
async fn inspect_purview_streaming_rejects_identity_before_draining() {
    let fixture = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let live = purview_live(&fixture.base, keyed_store());
    let mut data = object(r#"{"model":"gpt","messages":[{"role":"user","content":"hi"}]}"#);
    let stream_key = UserApiKey::new();
    let (writer, input) = mpsc::channel(1);
    let (output, _reader) = mpsc::channel(1);
    let stream: StreamCall<'_, NoAssembly> = StreamCall::Vendor(VendorStream {
        key: &stream_key,
        data: &mut data,
        input,
        output,
    });
    let outcome = live
        .streaming_iterator(stream)
        .now_or_never()
        .expect("identity rejection must not wait for stream items");
    let (identity_status, identity_detail) = http_failure(outcome);
    assert_eq!(identity_status, 400);
    assert_eq!(
        detail_text(&identity_detail, "error"),
        Some(NO_IDENTITY_ERROR)
    );
    drop(writer);
    assert!(scans(&fixture).is_empty());
}

#[tokio::test]
async fn inspect_purview_post_call_success_blocks_flagged_response() {
    let fixture = fixtures::serve_purview(200, PURVIEW_BLOCKING).await;
    let live = purview_live(&fixture.base, keyed_store());
    let mut data = object(CHAT_DATA);
    let mut response = value(
        r#"{"id":"c1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"secret"}}]}"#,
    );
    let result = live
        .post_call_success(
            Some(&key(r#"{"user_id":"user-1"}"#)),
            &mut data,
            Some(&mut response),
        )
        .await;
    let (post_status, post_detail) = http_failure(result);
    assert_eq!(post_status, 400);
    assert_eq!(detail_text(&post_detail, "activity"), Some("downloadText"));
    assert_eq!(scans(&fixture), vec![scan("downloadText", "secret")]);
}

#[tokio::test]
async fn inspect_purview_logging_hook_audits_prompt_and_response() {
    let fixture = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let live = purview_live(&fixture.base, keyed_store());
    let mut kwargs = object(LOGGING_KWARGS);
    let mut result = value(LOGGING_RESULT);
    let result_before = result.clone();
    live.logging_hook(&mut kwargs, &mut result, "completion")
        .await
        .unwrap();
    assert!(kwargs.contains_key("metadata"));
    assert_eq!(result, result_before);
    assert_eq!(
        scans(&fixture),
        vec![
            scan("uploadText", "hello"),
            scan("downloadText", "hi there")
        ]
    );
}

#[tokio::test]
async fn inspect_purview_logging_hook_swallows_audit_errors() {
    let failing = fixtures::serve_purview(500, "{}").await;
    let live = purview_live(&failing.base, keyed_store());
    let mut kwargs = object(LOGGING_KWARGS);
    let mut result = value(LOGGING_RESULT);
    let result_before = result.clone();
    live.logging_hook(&mut kwargs, &mut result, "completion")
        .await
        .unwrap();
    assert!(kwargs.contains_key("metadata"));
    assert_eq!(result, result_before);
    assert_eq!(
        scans(&failing),
        vec![
            scan("uploadText", "hello"),
            scan("downloadText", "hi there")
        ]
    );

    let idle = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let quiet = purview_live(&idle.base, keyed_store());
    let mut anonymous = object(r#"{"model":"gpt","messages":[{"role":"user","content":"hello"}]}"#);
    let mut anonymous_result = value(LOGGING_RESULT);
    quiet
        .logging_hook(&mut anonymous, &mut anonymous_result, "completion")
        .await
        .unwrap();
    assert!(scans(&idle).is_empty());
}

#[tokio::test]
async fn inspect_live_logging_hook_forwards_for_vendor_only() {
    let fixture = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let vendor = purview_live(&fixture.base, keyed_store());
    let mut kwargs = object(LOGGING_KWARGS);
    let mut result = value(LOGGING_RESULT);
    vendor
        .logging_hook(&mut kwargs, &mut result, "completion")
        .await
        .unwrap();
    assert_eq!(scans(&fixture).len(), 2);

    let plain = LiveGuardrail::Compression;
    let mut plain_kwargs = object(LOGGING_KWARGS);
    let mut plain_result = value(LOGGING_RESULT);
    let kwargs_before = plain_kwargs.clone();
    let result_before = plain_result.clone();
    plain
        .logging_hook(&mut plain_kwargs, &mut plain_result, "completion")
        .await
        .unwrap();
    assert_eq!(plain_kwargs, kwargs_before);
    assert_eq!(plain_result, result_before);
}
