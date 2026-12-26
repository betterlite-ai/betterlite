use std::collections::BTreeMap;
use std::future::ready;
use std::iter::repeat_n;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::noma_lifecycle::NomaCallback;
use betterlite_guardrails::noma_lifecycle::initializer::{
    BuildContext, GuardrailRequest, InitContext, initialize_guardrail,
};
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{base_builder, policy_builder};
use futures_util::StreamExt as _;
use futures_util::stream::iter as stream_iter;
use tokio::sync::mpsc;

use super::fixtures;
use super::test_ports::{key, live_vendor, live_with_tracker, params, ports};
use super::vendor_support::{
    CHAT_DATA, CHAT_RESULT, FIRST_CHUNK, STREAM_DATA, chunk_items, detail_text, http_failure,
    http_plain_failure, object, other_failure, run_pre, run_stream, value,
};
use crate::guardrail_dispatch::collected::Collected;
use crate::guardrail_dispatch::stream::{StreamCall, VendorStream};
use crate::guardrail_dispatch::tests::NoAssembly;

const NOMA_ALLOW: &str = r#"{"aggregatedScanResult":false}"#;
const NOMA_BLOCK: &str =
    r#"{"aggregatedScanResult":true,"scanResult":[{"role":"user","results":{}}]}"#;

fn noma_params(base: &str, extra: &str) -> String {
    format!(
        r#"{{"guardrail":"noma","mode":["pre_call","during_call","post_call"],"default_on":true,"api_key":"noma-key","api_base":"{base}"{extra}}}"#
    )
}

#[test]
fn detect_noma_initializer_registers_the_callback_in_collected() {
    let settings = ports();
    let environment: &dyn EnvironmentLookup = &*settings.environment;
    let client_builder = policy_builder(
        base_builder(),
        &settings.client.policy,
        TransportLimits::DEFAULT,
    );
    let context = BuildContext {
        env: environment,
        client_builder,
        tasks: settings.client.tracker.clone(),
        strict_modes: settings.strict_modes,
    };
    let parsed = params(&noma_params("http://127.0.0.1:9", ""));
    let request = GuardrailRequest {
        params: &parsed,
        guardrail_name: "guard-noma",
    };
    let mut collected = Collected::<NomaCallback>(None);
    let init = InitContext {
        build: context,
        registry: &mut collected,
    };
    initialize_guardrail(request, init).unwrap();
    assert!(collected.0.is_some());
}

fn context(body: &str) -> Object {
    let fields = object(body);
    let Some(GuardrailValue::Object(ctx)) = fields.get("x-noma-context") else {
        panic!("Noma request body has no x-noma-context object");
    };
    ctx.clone()
}

fn scan_data() -> Object {
    object(
        r#"{"model":"gpt","messages":[{"role":"user","content":"hello"}],"litellm_call_id":"call-1"}"#,
    )
}

#[tokio::test]
async fn detect_noma_pre_call_sends_key_fields_and_allows() {
    let fixture = fixtures::serve_noma(200, NOMA_ALLOW).await;
    let (live, _) = live_vendor("noma-pre-allow", &noma_params(&fixture.base, "")).await;
    let mut data = scan_data();
    let caller =
        key(r#"{"user_id":"user-1","user_email":"user@example.com","key_alias":"alias-1"}"#);
    let returned = run_pre(&live, &caller, &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(returned.get("messages"), data.get("messages"));
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/ai-dr/v2/prompt/scan");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer noma-key")
    );
    assert_eq!(requests[0].header("x-noma-request-id"), Some("call-1"));
    let ctx = context(&requests[0].body);
    assert_eq!(ctx.get("applicationId"), Some(&value(r#""alias-1""#)));
    assert_eq!(ctx.get("userId"), Some(&value(r#""user@example.com""#)));
    assert_eq!(ctx.get("sessionId"), Some(&value(r#""call-1""#)));
    assert_eq!(ctx.get("requestId"), Some(&value("null")));
    assert!(requests[0].body.contains(r#""role":"user""#));
    assert!(requests[0].body.contains(r#""hello""#));
}

#[tokio::test]
async fn detect_noma_pre_call_defaults_application_and_uses_user_id_without_email() {
    let fixture = fixtures::serve_noma(200, NOMA_ALLOW).await;
    let (live, _) = live_vendor("noma-pre-ids", &noma_params(&fixture.base, "")).await;
    let mut data = scan_data();
    run_pre(
        &live,
        &key(r#"{"user_id":"only-user"}"#),
        &mut data,
        "completion",
    )
    .await
    .unwrap();
    let ctx = context(&fixture.recorded()[0].body);
    assert_eq!(ctx.get("applicationId"), Some(&value(r#""litellm""#)));
    assert_eq!(ctx.get("userId"), Some(&value(r#""only-user""#)));

    let configured = fixtures::serve_noma(200, NOMA_ALLOW).await;
    let (configured_live, _) = live_vendor(
        "noma-pre-configured",
        &noma_params(&configured.base, r#","application_id":"app-1""#),
    )
    .await;
    let mut configured_data = scan_data();
    run_pre(
        &configured_live,
        &key(r#"{"key_alias":"alias-1"}"#),
        &mut configured_data,
        "completion",
    )
    .await
    .unwrap();
    let configured_ctx = context(&configured.recorded()[0].body);
    assert_eq!(
        configured_ctx.get("applicationId"),
        Some(&value(r#""app-1""#))
    );
    assert_eq!(configured_ctx.get("userId"), Some(&value("null")));
}

#[tokio::test]
async fn detect_noma_pre_call_blocks_with_scan_result_details() {
    let fixture = fixtures::serve_noma(200, NOMA_BLOCK).await;
    let (live, _) = live_vendor("noma-pre-block", &noma_params(&fixture.base, "")).await;
    let mut data = scan_data();
    let (status, detail) = http_failure(
        run_pre(
            &live,
            &key(r#"{"user_id":"user-1"}"#),
            &mut data,
            "completion",
        )
        .await,
    );
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Request blocked by Noma guardrail")
    );
    assert_eq!(
        detail.get("details"),
        Some(&value(r#"[{"role":"user","results":{}}]"#))
    );
}

#[tokio::test]
async fn detect_noma_pre_call_maps_backend_failure_to_http() {
    let fixture = fixtures::serve_noma(503, "{}").await;
    let (live, _) = live_vendor("noma-pre-error", &noma_params(&fixture.base, "")).await;
    let mut data = scan_data();
    let (status, detail) =
        http_plain_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 500);
    assert!(detail.contains("503"));
}

#[tokio::test]
async fn detect_noma_moderation_allows_and_blocks() {
    let allow = fixtures::serve_noma(200, NOMA_ALLOW).await;
    let (live, _) = live_vendor("noma-mod-allow", &noma_params(&allow.base, "")).await;
    let mut data = scan_data();
    live.moderation(
        Some(&key(r#"{"user_id":"user-1"}"#)),
        &mut data,
        "completion",
    )
    .await
    .unwrap();
    assert_eq!(allow.requests(), 1);
    let body = allow.recorded()[0].body.clone();
    assert_eq!(
        context(&body).get("applicationId"),
        Some(&value(r#""litellm""#))
    );

    let block = fixtures::serve_noma(200, NOMA_BLOCK).await;
    let (block_live, _) = live_vendor("noma-mod-block", &noma_params(&block.base, "")).await;
    let mut block_data = scan_data();
    let (status, detail) = http_failure(
        block_live
            .moderation(Some(&key("{}")), &mut block_data, "completion")
            .await,
    );
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Request blocked by Noma guardrail")
    );
}

#[tokio::test]
async fn detect_noma_post_call_scans_response_and_blocks() {
    let allow = fixtures::serve_noma(200, NOMA_ALLOW).await;
    let (live, _) = live_vendor("noma-post-allow", &noma_params(&allow.base, "")).await;
    let mut data = scan_data();
    let mut response = value(CHAT_RESULT);
    let caller = key(r#"{"user_id":"user-1","user_email":"user@example.com"}"#);
    let returned = live
        .post_call_success(Some(&caller), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, None);
    let requests = allow.recorded();
    assert_eq!(requests.len(), 1);
    let ctx = context(&requests[0].body);
    assert_eq!(ctx.get("requestId"), Some(&value(r#""c1""#)));
    assert_eq!(ctx.get("sessionId"), Some(&value(r#""call-1""#)));
    assert_eq!(ctx.get("userId"), Some(&value(r#""user@example.com""#)));
    assert!(requests[0].body.contains(r#""role":"assistant""#));
    assert!(requests[0].body.contains(r#""there""#));

    let block = fixtures::serve_noma(200, NOMA_BLOCK).await;
    let (block_live, _) = live_vendor("noma-post-block", &noma_params(&block.base, "")).await;
    let mut block_data = object(CHAT_DATA);
    let mut block_response = value(CHAT_RESULT);
    let (status, detail) = http_failure(
        block_live
            .post_call_success(Some(&key("{}")), &mut block_data, Some(&mut block_response))
            .await,
    );
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Request blocked by Noma guardrail")
    );
}

#[tokio::test]
async fn detect_noma_streaming_scans_assembled_response_and_replays_one_chunk() {
    let fixture = fixtures::serve_noma(200, NOMA_ALLOW).await;
    let (live, _) = live_vendor("noma-stream-allow", &noma_params(&fixture.base, "")).await;
    let stream_key: UserApiKey = BTreeMap::from([(
        "user_email".to_owned(),
        GuardrailValue::Text("stream@example.com".to_owned()),
    )]);
    let mut data = object(STREAM_DATA);
    let (outcome, collected) = run_stream(&live, &stream_key, &mut data, chunk_items()).await;
    outcome.unwrap();
    assert_eq!(collected.len(), 1);
    let StreamItem::Json(chunk) = &collected[0] else {
        panic!("the replayed chunk is not JSON");
    };
    let GuardrailValue::Object(fields) = chunk else {
        panic!("the replayed chunk is not an object");
    };
    assert_eq!(
        fields.get("object"),
        Some(&value(r#""chat.completion.chunk""#))
    );
    assert_eq!(fields.get("id"), Some(&value(r#""chatcmpl-1""#)));
    assert!(matches!(
        fields.get("choices"),
        Some(GuardrailValue::Array(choices)) if !choices.is_empty()
    ));
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    let ctx = context(&requests[0].body);
    assert_eq!(ctx.get("requestId"), Some(&value(r#""chatcmpl-1""#)));
    assert_eq!(ctx.get("userId"), Some(&value(r#""stream@example.com""#)));
    assert!(requests[0].body.contains(r#""role":"assistant""#));
    assert!(requests[0].body.contains(r#""hello""#));
}

#[tokio::test]
async fn detect_noma_streaming_blocks_flagged_chunk_and_propagates_errors() {
    let block = fixtures::serve_noma(200, NOMA_BLOCK).await;
    let (live, _) = live_vendor("noma-stream-block", &noma_params(&block.base, "")).await;
    let stream_key = UserApiKey::new();
    let mut data = object(STREAM_DATA);
    let (outcome, collected) = run_stream(&live, &stream_key, &mut data, chunk_items()).await;
    let (status, detail) = http_failure(outcome);
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Request blocked by Noma guardrail")
    );
    assert!(collected.is_empty());
    let requests = block.recorded();
    assert_eq!(requests.len(), 1);
    let ctx = context(&requests[0].body);
    assert_eq!(ctx.get("requestId"), Some(&value(r#""chatcmpl-1""#)));
    assert!(requests[0].body.contains(r#""role":"assistant""#));
    assert!(requests[0].body.contains(r#""hello""#));

    let failing = fixtures::serve_noma(500, "{}").await;
    let (failing_live, _) = live_vendor("noma-stream-error", &noma_params(&failing.base, "")).await;
    let mut failing_data = object(STREAM_DATA);
    let (failing_outcome, failing_collected) =
        run_stream(&failing_live, &stream_key, &mut failing_data, chunk_items()).await;
    let (failing_status, failing_detail) = http_plain_failure(failing_outcome);
    assert_eq!(failing_status, 500);
    assert!(failing_detail.contains("500"));
    assert!(failing_collected.is_empty());
}

#[tokio::test]
async fn detect_noma_streaming_without_chunks_makes_no_request() {
    let fixture = fixtures::serve_noma(200, NOMA_ALLOW).await;
    let (live, _) = live_vendor("noma-stream-empty", &noma_params(&fixture.base, "")).await;
    let stream_key = UserApiKey::new();
    let mut data = object(STREAM_DATA);
    let (outcome, collected) = run_stream(&live, &stream_key, &mut data, Vec::new()).await;
    outcome.unwrap();
    assert!(collected.is_empty());
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn detect_noma_monitor_mode_spawns_background_scan_on_client_tracker() {
    let fixture = fixtures::serve_noma_gated(200, NOMA_ALLOW).await;
    let config = noma_params(&fixture.base, r#","monitor_mode":true"#);
    let (live, _base, tracker) = live_with_tracker(ports(), "noma-monitor", &config).await;
    assert_eq!(tracker.len(), 0);
    let mut data = scan_data();
    let caller = key(r#"{"user_id":"user-1","user_email":"user@example.com"}"#);
    let returned = run_pre(&live, &caller, &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(returned.get("messages"), data.get("messages"));
    assert_eq!(tracker.len(), 1);
    fixture.release();
    tracker.close();
    tracker.wait().await;
    assert_eq!(tracker.len(), 0);
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/ai-dr/v2/prompt/scan");
    let ctx = context(&requests[0].body);
    assert_eq!(ctx.get("userId"), Some(&value(r#""user@example.com""#)));
    assert!(requests[0].body.contains(r#""hello""#));
}

#[tokio::test]
async fn detect_noma_streaming_rejects_an_oversized_stream_before_it_ends() {
    let (live, _) = live_vendor("noma-stream-budget", &noma_params("http://127.0.0.1:9", "")).await;
    let stream_key = UserApiKey::new();
    let mut data = object(STREAM_DATA);
    let chunk = value(FIRST_CHUNK);
    let (writer, input) = mpsc::channel::<StreamItem>(16);
    let (output, mut reader) = mpsc::channel::<StreamItem>(16);
    let feed = async move {
        let sender = &writer;
        stream_iter(repeat_n(chunk, 100_000_usize))
            .then(move |item| async move { sender.send(StreamItem::Json(item)).await.is_ok() })
            .take_while(|sent| ready(*sent))
            .count()
            .await
    };
    let stream: StreamCall<'_, NoAssembly> = StreamCall::Vendor(VendorStream {
        key: &stream_key,
        data: &mut data,
        input,
        output,
    });
    let (sent, outcome) = tokio::join!(feed, live.streaming_iterator(stream));
    let message = other_failure(outcome);
    assert!(message.contains("retained-output limit"));
    assert!(sent < 100_000);
    let mut replayed = Vec::new();
    while let Some(item) = reader.recv().await {
        replayed.push(item);
    }
    assert!(replayed.is_empty());
}
