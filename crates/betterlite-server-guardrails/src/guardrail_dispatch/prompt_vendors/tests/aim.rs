use betterlite_guardrails::aim::error::AimError;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::prompt_vendor_error::PromptVendorError;

use super::super::{MOD, POST, PRE, STREAM, overrides};
use super::fixtures;
use super::test_ports::{env_ports, key, key_map, live_vendor, live_with, ports, try_live};
use super::vendor_support::{
    CHAT_DATA, CHAT_RESULT, FIRST_CHUNK, SECOND_CHUNK, STREAM_DATA, chunk_items,
    http_plain_failure, object, response_content, run_pre, run_stream, value, vendor_name,
};

const AIM_ALLOW: &str = r#"{"required_action":{"action_type":"monitor_action"}}"#;
const AIM_BLOCK: &str =
    r#"{"required_action":{"action_type":"block_action","detection_message":"blocked by aim"}}"#;
const AIM_REDACT: &str = r#"{"required_action":{"action_type":"anonymize_action"},"redacted_chat":{"all_redacted_messages":[{"role":"user","content":"redacted hello"}]}}"#;
const AIM_POST_REDACT: &str = r#"{"required_action":{"action_type":"anonymize_action"},"redacted_chat":{"all_redacted_messages":[{"role":"user","content":"hello"},{"role":"assistant","content":"redacted there"}]}}"#;

fn aim_params(base: &str) -> String {
    format!(
        r#"{{"guardrail":"aim","mode":["pre_call","during_call","post_call"],"default_on":true,"api_key":"aim-key","api_base":"{base}"}}"#
    )
}

#[tokio::test]
async fn prompt_aim_builds_with_class_and_overrides() {
    let fixture = fixtures::serve_aim(200, AIM_ALLOW).await;
    let (live, _) = live_vendor("aim-build", &aim_params(&fixture.base)).await;
    assert_eq!(vendor_name(&live), "AimGuardrail");
    assert_eq!(live.overrides(), overrides(PRE | MOD | POST | STREAM));
    assert!(!live.overrides().apply_guardrail);
}

#[tokio::test]
async fn prompt_aim_pre_call_allows_and_sends_identity_headers() {
    let fixture = fixtures::serve_aim(200, AIM_ALLOW).await;
    let (live, _) = live_vendor("aim-pre-allow", &aim_params(&fixture.base)).await;
    let mut data = object(
        r#"{"model":"gpt","messages":[{"role":"user","content":"hello"}],"litellm_call_id":"call-1","metadata":{"headers":{"x-aim-user-email":"user@example.com"}}}"#,
    );
    let caller = key(r#"{"key_alias":"alias-1"}"#);
    let returned = run_pre(&live, &caller, &mut data, "completion")
        .await
        .unwrap();
    assert!(returned.contains_key("messages"));
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/fw/v1/analyze");
    assert_eq!(requests[0].authorization.as_deref(), Some("Bearer aim-key"));
    assert_eq!(requests[0].header("x-aim-litellm-hook"), Some("pre_call"));
    assert_eq!(requests[0].header("x-aim-litellm-version"), Some("1.105.1"));
    assert_eq!(
        requests[0].header("x-aim-gateway-key-alias"),
        Some("alias-1")
    );
    assert_eq!(
        requests[0].header("x-aim-user-email"),
        Some("user@example.com")
    );
    assert_eq!(requests[0].header("x-aim-call-id"), Some("call-1"));
    assert_eq!(
        object(&requests[0].body).get("messages"),
        Some(&value(r#"[{"role":"user","content":"hello"}]"#))
    );
}

#[tokio::test]
async fn prompt_aim_pre_call_blocks_with_plain_http_error() {
    let fixture = fixtures::serve_aim(200, AIM_BLOCK).await;
    let (live, _) = live_vendor("aim-pre-block", &aim_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let (status, detail) =
        http_plain_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 400);
    assert_eq!(detail, "blocked by aim");
    assert_eq!(fixture.requests(), 1);
}

#[tokio::test]
async fn prompt_aim_pre_call_rewrites_anonymized_request() {
    let fixture = fixtures::serve_aim(200, AIM_REDACT).await;
    let (live, _) = live_vendor("aim-pre-redact", &aim_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(
        returned.get("messages"),
        Some(&value(r#"[{"role":"user","content":"redacted hello"}]"#))
    );
}

#[tokio::test]
async fn prompt_aim_pre_call_skips_embeddings_unless_configured() {
    let skipped = fixtures::serve_aim(200, AIM_BLOCK).await;
    let (plain, _) = live_vendor("aim-embed-skip", &aim_params(&skipped.base)).await;
    let mut data = object(CHAT_DATA);
    run_pre(&plain, &key("{}"), &mut data, "embedding")
        .await
        .unwrap();
    assert_eq!(skipped.requests(), 0);
    let checked = fixtures::serve_aim(200, AIM_ALLOW).await;
    let config = format!(
        r#"{{"guardrail":"aim","mode":["pre_call"],"default_on":true,"api_key":"aim-key","api_base":"{}","inspect_embeddings":true}}"#,
        checked.base
    );
    let (inspect, _) = live_vendor("aim-embed-check", &config).await;
    let mut embedded = object(CHAT_DATA);
    run_pre(&inspect, &key("{}"), &mut embedded, "embedding")
        .await
        .unwrap();
    assert_eq!(checked.requests(), 1);
}

#[tokio::test]
async fn prompt_aim_moderation_allows_with_alias_header() {
    let fixture = fixtures::serve_aim(200, AIM_ALLOW).await;
    let (live, _) = live_vendor("aim-mod-allow", &aim_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let caller = key(r#"{"key_alias":"alias-1"}"#);
    live.moderation(Some(&caller), &mut data, "completion")
        .await
        .unwrap();
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("x-aim-litellm-hook"), Some("moderation"));
    assert_eq!(
        requests[0].header("x-aim-gateway-key-alias"),
        Some("alias-1")
    );
    assert_eq!(
        object(&requests[0].body),
        object(r#"{"messages":[{"role":"user","content":"hello"}]}"#)
    );
}

#[tokio::test]
async fn prompt_aim_moderation_blocks() {
    let fixture = fixtures::serve_aim(200, AIM_BLOCK).await;
    let (live, _) = live_vendor("aim-mod-block", &aim_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let (status, detail) = http_plain_failure(
        live.moderation(Some(&key("{}")), &mut data, "completion")
            .await,
    );
    assert_eq!(status, 400);
    assert_eq!(detail, "blocked by aim");
}

#[tokio::test]
async fn prompt_aim_post_call_allows_and_sends_output_request() {
    let fixture = fixtures::serve_aim(200, AIM_ALLOW).await;
    let (live, _) = live_vendor("aim-post-allow", &aim_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let caller = key(r#"{"key_alias":"alias-1"}"#);
    let mut response = value(CHAT_RESULT);
    let returned = live
        .post_call_success(Some(&caller), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, Some(response.clone()));
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/fw/v1/analyze");
    assert_eq!(requests[0].header("x-aim-litellm-hook"), Some("output"));
    assert_eq!(
        requests[0].header("x-aim-gateway-key-alias"),
        Some("alias-1")
    );
    assert_eq!(
        object(&requests[0].body).get("messages"),
        Some(&value(
            r#"[{"role":"user","content":"hello"},{"role":"assistant","content":"there"}]"#
        ))
    );
}

#[tokio::test]
async fn prompt_aim_post_call_blocks_chat_completion() {
    let fixture = fixtures::serve_aim(200, AIM_BLOCK).await;
    let (live, _) = live_vendor("aim-post-block", &aim_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let mut response = value(CHAT_RESULT);
    let (status, detail) = http_plain_failure(
        live.post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
            .await,
    );
    assert_eq!(status, 400);
    assert_eq!(detail, "blocked by aim");
    assert_eq!(response_content(&response), Some("there".to_owned()));
}

#[tokio::test]
async fn prompt_aim_post_call_rewrites_anonymized_output() {
    let fixture = fixtures::serve_aim(200, AIM_POST_REDACT).await;
    let (live, _) = live_vendor("aim-post-redact", &aim_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let mut response = value(CHAT_RESULT);
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, Some(response.clone()));
    assert_eq!(
        response_content(&response),
        Some("redacted there".to_owned())
    );
    assert_eq!(fixture.requests(), 1);
}

#[tokio::test]
async fn prompt_aim_post_call_leaves_other_response_objects_alone() {
    let fixture = fixtures::serve_aim(200, AIM_BLOCK).await;
    let (live, _) = live_vendor("aim-post-other", &aim_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let mut response = value(r#"{"id":"r1","object":"text_completion"}"#);
    let before = response.clone();
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, Some(before));
    assert_eq!(fixture.requests(), 0);
}

fn assert_aim_stream_handshake(fixture: &fixtures::SocketFixture) {
    assert_eq!(fixture.path(), "/fw/v1/analyze/stream");
    assert_eq!(
        fixture.header("authorization").as_deref(),
        Some("Bearer aim-key")
    );
    assert_eq!(
        fixture.header("x-aim-litellm-hook").as_deref(),
        Some("output")
    );
    assert_eq!(
        fixture.header("x-aim-litellm-version").as_deref(),
        Some("1.105.1")
    );
    assert_eq!(
        fixture.header("x-aim-gateway-key-alias").as_deref(),
        Some("alias-1")
    );
}

#[tokio::test]
async fn prompt_aim_stream_inspects_chunks_and_returns_verified_frames() {
    let fixture = fixtures::serve_socket_frames(&[
        r#"{"verified_chunk":{"choices":[{"delta":{"content":"he"}}]}}"#,
        r#"{"done":true}"#,
    ])
    .await;
    let (live, _) = live_vendor("aim-stream-allow", &aim_params(&fixture.base)).await;
    let mut data = object(STREAM_DATA);
    let key = key_map(r#"{"key_alias":"alias-1"}"#);
    let (outcome, collected) = run_stream(&live, &key, &mut data, chunk_items()).await;
    outcome.unwrap();
    assert_eq!(collected.len(), 1);
    let StreamItem::Json(chunk) = &collected[0] else {
        panic!("expected a JSON chunk");
    };
    assert!(
        serde_json::to_string(chunk)
            .unwrap()
            .contains(r#""content":"he""#)
    );
    assert_aim_stream_handshake(&fixture);
    let received = fixture.received();
    assert_eq!(received.len(), 3);
    assert_eq!(object(&received[0]), object(FIRST_CHUNK));
    assert_eq!(object(&received[1]), object(SECOND_CHUNK));
    assert_eq!(received[2], r#"{"done":true}"#);
}

#[tokio::test]
async fn prompt_aim_stream_blocks_flagged_stream() {
    let fixture =
        fixtures::serve_socket_frames(&[r#"{"blocking_message":"blocked by aim"}"#]).await;
    let (live, _) = live_vendor("aim-stream-block", &aim_params(&fixture.base)).await;
    let mut data = object(STREAM_DATA);
    let key = key_map("{}");
    let (outcome, collected) = run_stream(&live, &key, &mut data, chunk_items()).await;
    let (status, detail) = http_plain_failure(outcome);
    assert_eq!(status, 500);
    assert_eq!(detail, "blocked by aim");
    assert!(collected.is_empty());
}

#[tokio::test]
async fn prompt_aim_stream_gate_off_forwards_without_connecting() {
    let fixture = fixtures::serve_socket_frames(&[]).await;
    let config = format!(
        r#"{{"guardrail":"aim","mode":["post_call"],"default_on":false,"api_key":"aim-key","api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _) = live_vendor("aim-stream-off", &config).await;
    let mut data = object(STREAM_DATA);
    let key = key_map("{}");
    let items = chunk_items();
    let expected = items.clone();
    let (outcome, collected) = run_stream(&live, &key, &mut data, items).await;
    outcome.unwrap();
    assert_eq!(collected, expected);
    assert_eq!(fixture.path(), "");
}

#[tokio::test]
async fn prompt_aim_stream_sends_byte_chunks_raw() {
    let fixture = fixtures::serve_socket_frames(&[
        r#"{"verified_chunk":{"choices":[{"delta":{"content":"he"}}]}}"#,
        r#"{"done":true}"#,
    ])
    .await;
    let (live, _) = live_vendor("aim-stream-bytes", &aim_params(&fixture.base)).await;
    let mut data = object(STREAM_DATA);
    let key = key_map("{}");
    let items = vec![StreamItem::Bytes(SECOND_CHUNK.as_bytes().to_vec())];
    let (outcome, collected) = run_stream(&live, &key, &mut data, items).await;
    outcome.unwrap();
    assert_eq!(collected.len(), 1);
    let received = fixture.received();
    assert_eq!(received.first().map(String::as_str), Some(SECOND_CHUNK));
}

#[tokio::test]
async fn prompt_aim_build_reads_environment_fallback() {
    let fixture = fixtures::serve_aim(200, AIM_ALLOW).await;
    let settings = env_ports(&[("AIM_API_KEY", "env-key"), ("AIM_API_BASE", &fixture.base)]);
    let (live, _) = live_with(
        settings,
        "aim-env",
        r#"{"guardrail":"aim","mode":["pre_call"],"default_on":true}"#,
    )
    .await;
    let mut data = object(CHAT_DATA);
    run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(
        fixture.recorded()[0].authorization.as_deref(),
        Some("Bearer env-key")
    );
}

#[tokio::test]
async fn prompt_aim_build_maps_startup_errors() {
    let (missing, _) = try_live(
        ports(),
        "aim-missing",
        r#"{"guardrail":"aim","mode":["pre_call"],"default_on":true}"#,
    )
    .await;
    let Err(error) = missing else {
        panic!("expected the missing key to fail the build");
    };
    assert!(matches!(
        &error,
        ClassBuildError::PromptVendor(PromptVendorError::Aim(AimError::MissingSecrets))
    ));
    assert!(!error.skips_startup());
    let (bad, _) = try_live(
        ports(),
        "aim-timeout",
        r#"{"guardrail":"aim","mode":["pre_call"],"default_on":true,"api_key":"k","timeout":-1}"#,
    )
    .await;
    let Err(timeout_error) = bad else {
        panic!("expected the timeout to fail the build");
    };
    assert!(matches!(
        &timeout_error,
        ClassBuildError::PromptVendor(PromptVendorError::Timeout(..))
    ));
    assert!(timeout_error.skips_startup());
}
