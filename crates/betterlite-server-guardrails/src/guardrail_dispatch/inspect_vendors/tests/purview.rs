use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::purview_dlp_evaluation::user_id_blocking::{
    NO_IDENTITY_ERROR, UNTRUSTED_IDENTITY_ERROR,
};

use crate::guardrail_dispatch::live::LiveGuardrail;

use super::fixtures;
use super::test_ports::key;
use super::vendor_support::{
    CHAT_DATA, LOGGING_KWARGS, LOGGING_RESULT, PURVIEW_BLOCKING, PURVIEW_PASSING, chunk_items,
    detail_text, object, purview_live, run_stream, scan, scans, value,
};

#[tokio::test]
async fn inspect_purview_pre_call_blocks_with_trusted_key_identity() {
    let fixture = fixtures::serve_purview(200, PURVIEW_BLOCKING).await;
    let live = purview_live(&fixture.base);
    let mut data = object(r#"{"model":"gpt","messages":[{"role":"user","content":"secret"}]}"#);
    let result = live
        .pre_call(&key(r#"{"user_id":"user-1"}"#), &mut data, "completion")
        .await;
    let Err(GuardrailFailure::HttpObject { status, detail }) = result else {
        panic!("purview pre_call did not return an HTTP object failure");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Microsoft Purview DLP: Content blocked by policy")
    );
    assert_eq!(detail_text(&detail, "activity"), Some("uploadText"));
    assert_eq!(scans(&fixture), vec![scan("uploadText", "secret")]);
}

#[tokio::test]
async fn inspect_purview_pre_call_allows_clean_prompt() {
    let fixture = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let live = purview_live(&fixture.base);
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
async fn inspect_purview_pre_call_rejects_untrusted_or_missing_identity() {
    let fixture = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let live = purview_live(&fixture.base);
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
    let Err(GuardrailFailure::HttpObject { status, detail }) = untrusted else {
        panic!("untrusted purview identity did not return an HTTP object failure");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some(UNTRUSTED_IDENTITY_ERROR)
    );
    assert!(detail.get("activity").is_none());

    let mut anonymous_data = hinted;
    let anonymous = live
        .pre_call(&key("{}"), &mut anonymous_data, "completion")
        .await;
    let Err(GuardrailFailure::HttpObject { status, detail }) = anonymous else {
        panic!("anonymous purview identity did not return an HTTP object failure");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some(UNTRUSTED_IDENTITY_ERROR)
    );

    let mut missing_data = object(CHAT_DATA);
    let missing = live
        .pre_call(&key("{}"), &mut missing_data, "completion")
        .await;
    let Err(GuardrailFailure::HttpObject { status, detail }) = missing else {
        panic!("missing purview identity did not return an HTTP object failure");
    };
    assert_eq!(status, 400);
    assert_eq!(detail_text(&detail, "error"), Some(NO_IDENTITY_ERROR));
    assert!(scans(&fixture).is_empty());
}

#[tokio::test]
async fn inspect_purview_streaming_blocks_flagged_output() {
    let fixture = fixtures::serve_purview(200, PURVIEW_BLOCKING).await;
    let live = purview_live(&fixture.base);
    let key = BTreeMap::from([(
        "user_id".to_owned(),
        GuardrailValue::Text("user-1".to_owned()),
    )]);
    let mut data = object(r#"{"model":"gpt","messages":[{"role":"user","content":"hi"}]}"#);
    let (outcome, collected) = run_stream(&live, &key, &mut data, chunk_items()).await;
    let Err(GuardrailFailure::HttpObject { status, detail }) = outcome else {
        panic!("purview streaming did not return an HTTP object failure");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Microsoft Purview DLP: Content blocked by policy")
    );
    assert_eq!(detail_text(&detail, "activity"), Some("downloadText"));
    assert!(collected.is_empty());
    assert_eq!(scans(&fixture), vec![scan("downloadText", "hello")]);
}

#[tokio::test]
async fn inspect_purview_streaming_allows_clean_chunks() {
    let fixture = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let live = purview_live(&fixture.base);
    let key = BTreeMap::from([(
        "user_id".to_owned(),
        GuardrailValue::Text("user-1".to_owned()),
    )]);
    let mut data = object(r#"{"model":"gpt","messages":[{"role":"user","content":"hi"}]}"#);
    let items = chunk_items();
    let (outcome, collected) = run_stream(&live, &key, &mut data, items.clone()).await;
    outcome.unwrap();
    assert_eq!(collected, items);
    assert_eq!(scans(&fixture), vec![scan("downloadText", "hello")]);
}

#[tokio::test]
async fn inspect_purview_streaming_passes_bytes_and_rejects_missing_identity() {
    let fixture = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let live = purview_live(&fixture.base);
    let empty = UserApiKey::new();
    let mut data = object(r#"{"model":"gpt","messages":[{"role":"user","content":"hi"}]}"#);
    let raw = StreamItem::Bytes(b"data: x\n\n".to_vec());
    let (bytes_outcome, bytes_collected) =
        run_stream(&live, &empty, &mut data, vec![raw.clone()]).await;
    bytes_outcome.unwrap();
    assert_eq!(bytes_collected, vec![raw]);
    let (missing, collected) = run_stream(&live, &empty, &mut data, chunk_items()).await;
    let Err(GuardrailFailure::HttpObject { status, detail }) = missing else {
        panic!("untrusted purview streaming did not return an HTTP object failure");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some(UNTRUSTED_IDENTITY_ERROR)
    );
    assert!(collected.is_empty());
    assert!(scans(&fixture).is_empty());
}

#[tokio::test]
async fn inspect_purview_post_call_success_blocks_flagged_response() {
    let fixture = fixtures::serve_purview(200, PURVIEW_BLOCKING).await;
    let live = purview_live(&fixture.base);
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
    let Err(GuardrailFailure::HttpObject { status, detail }) = result else {
        panic!("purview post_call_success did not return an HTTP object failure");
    };
    assert_eq!(status, 400);
    assert_eq!(detail_text(&detail, "activity"), Some("downloadText"));
    assert_eq!(scans(&fixture), vec![scan("downloadText", "secret")]);
}

#[tokio::test]
async fn inspect_purview_logging_hook_audits_prompt_and_response() {
    let fixture = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let live = purview_live(&fixture.base);
    let mut kwargs = object(LOGGING_KWARGS);
    let mut result = value(LOGGING_RESULT);
    let kwargs_before = kwargs.clone();
    let result_before = result.clone();
    live.logging_hook(&mut kwargs, &mut result, "completion")
        .await
        .unwrap();
    assert_eq!(kwargs, kwargs_before);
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
    let live = purview_live(&failing.base);
    let mut kwargs = object(LOGGING_KWARGS);
    let mut result = value(LOGGING_RESULT);
    let kwargs_before = kwargs.clone();
    let result_before = result.clone();
    live.logging_hook(&mut kwargs, &mut result, "completion")
        .await
        .unwrap();
    assert_eq!(kwargs, kwargs_before);
    assert_eq!(result, result_before);
    assert_eq!(
        scans(&failing),
        vec![
            scan("uploadText", "hello"),
            scan("downloadText", "hi there")
        ]
    );

    let idle = fixtures::serve_purview(200, PURVIEW_PASSING).await;
    let quiet = purview_live(&idle.base);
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
    let vendor = purview_live(&fixture.base);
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
