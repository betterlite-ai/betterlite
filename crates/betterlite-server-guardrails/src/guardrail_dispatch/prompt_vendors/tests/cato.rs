use betterlite_guardrails::cato::error::CatoError;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::prompt_vendor_error::PromptVendorError;

use super::super::{MOD, POST, PRE, STREAM, overrides};
use super::fixtures;
use super::test_ports::{env_ports, key, key_map, live_vendor, live_with, ports, try_live};
use super::vendor_support::{
    CHAT_DATA, CHAT_RESULT, FIRST_CHUNK, SECOND_CHUNK, STREAM_DATA, chunk_items,
    http_plain_failure, object, run_pre, run_stream, value, vendor_name,
};

const CATO_ALLOW: &str = "{}";
const CATO_BLOCK: &str =
    r#"{"required_action":{"action_type":"block_action","detection_message":"blocked by cato"}}"#;
const CALLER: &str = r#"{"key_alias":"alias-1","user_email":"user@example.com"}"#;

fn cato_params(base: &str) -> String {
    format!(
        r#"{{"guardrail":"cato_networks","mode":["pre_call","during_call","post_call"],"default_on":true,"api_key":"cato-key","api_base":"{base}"}}"#
    )
}

#[tokio::test]
async fn prompt_cato_builds_with_class_and_overrides() {
    let fixture = fixtures::serve_cato(200, CATO_ALLOW).await;
    let (live, _) = live_vendor("cato-build", &cato_params(&fixture.base)).await;
    assert_eq!(vendor_name(&live), "CatoNetworksGuardrail");
    assert_eq!(live.overrides(), overrides(PRE | MOD | POST | STREAM));
    assert!(!live.overrides().apply_guardrail);
}

#[tokio::test]
async fn prompt_cato_pre_call_allows_and_sends_identity_headers() {
    let fixture = fixtures::serve_cato(200, CATO_ALLOW).await;
    let (live, _) = live_vendor("cato-pre-allow", &cato_params(&fixture.base)).await;
    let mut data = object(
        r#"{"model":"gpt","messages":[{"role":"user","content":"hello"}],"litellm_call_id":"call-1"}"#,
    );
    let caller = key(CALLER);
    let returned = run_pre(&live, &caller, &mut data, "completion")
        .await
        .unwrap();
    assert!(returned.contains_key("messages"));
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/fw/v1/analyze");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer cato-key")
    );
    assert_eq!(requests[0].header("x-cato-litellm-hook"), Some("pre_call"));
    assert_eq!(
        requests[0].header("x-cato-litellm-version"),
        Some("1.105.1")
    );
    assert_eq!(
        requests[0].header("x-cato-gateway-key-alias"),
        Some("alias-1")
    );
    assert_eq!(
        requests[0].header("x-cato-user-email"),
        Some("user@example.com")
    );
    assert_eq!(requests[0].header("x-cato-call-id"), Some("call-1"));
    assert_eq!(
        object(&requests[0].body),
        object(r#"{"messages":[{"role":"user","content":"hello"}]}"#)
    );
}

#[tokio::test]
async fn prompt_cato_pre_call_blocks_with_detection_message() {
    let fixture = fixtures::serve_cato(200, CATO_BLOCK).await;
    let (live, _) = live_vendor("cato-pre-block", &cato_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let (status, detail) =
        http_plain_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 400);
    assert_eq!(detail, "blocked by cato");
    assert_eq!(fixture.requests(), 1);
}

#[tokio::test]
async fn prompt_cato_pre_call_skips_embeddings_unless_configured() {
    let skipped = fixtures::serve_cato(200, CATO_BLOCK).await;
    let (plain, _) = live_vendor("cato-embed-skip", &cato_params(&skipped.base)).await;
    let mut data = object(CHAT_DATA);
    run_pre(&plain, &key("{}"), &mut data, "embedding")
        .await
        .unwrap();
    assert_eq!(skipped.requests(), 0);
    let checked = fixtures::serve_cato(200, CATO_ALLOW).await;
    let config = format!(
        r#"{{"guardrail":"cato_networks","mode":["pre_call"],"default_on":true,"api_key":"cato-key","api_base":"{}","inspect_embeddings":true}}"#,
        checked.base
    );
    let (inspect, _) = live_vendor("cato-embed-check", &config).await;
    let mut embedded = object(CHAT_DATA);
    run_pre(&inspect, &key("{}"), &mut embedded, "embedding")
        .await
        .unwrap();
    assert_eq!(checked.requests(), 1);
}

#[tokio::test]
async fn prompt_cato_moderation_allows_with_identity_headers() {
    let fixture = fixtures::serve_cato(200, CATO_ALLOW).await;
    let (live, _) = live_vendor("cato-mod-allow", &cato_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let caller = key(CALLER);
    live.moderation(Some(&caller), &mut data, "completion")
        .await
        .unwrap();
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("x-cato-litellm-hook"),
        Some("moderation")
    );
    assert_eq!(
        requests[0].header("x-cato-gateway-key-alias"),
        Some("alias-1")
    );
    assert_eq!(
        requests[0].header("x-cato-user-email"),
        Some("user@example.com")
    );
}

#[tokio::test]
async fn prompt_cato_moderation_blocks() {
    let fixture = fixtures::serve_cato(200, CATO_BLOCK).await;
    let (live, _) = live_vendor("cato-mod-block", &cato_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let (status, detail) = http_plain_failure(
        live.moderation(Some(&key("{}")), &mut data, "completion")
            .await,
    );
    assert_eq!(status, 400);
    assert_eq!(detail, "blocked by cato");
}

#[tokio::test]
async fn prompt_cato_post_call_allows_chat_completion() {
    let fixture = fixtures::serve_cato(200, CATO_ALLOW).await;
    let (live, _) = live_vendor("cato-post-allow", &cato_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let caller = key(CALLER);
    let mut response = value(CHAT_RESULT);
    let returned = live
        .post_call_success(Some(&caller), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, Some(response.clone()));
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/fw/v1/analyze");
    assert_eq!(requests[0].header("x-cato-litellm-hook"), Some("output"));
    assert_eq!(
        requests[0].header("x-cato-gateway-key-alias"),
        Some("alias-1")
    );
    assert_eq!(
        requests[0].header("x-cato-user-email"),
        Some("user@example.com")
    );
    assert_eq!(
        object(&requests[0].body).get("messages"),
        Some(&value(
            r#"[{"role":"user","content":"hello"},{"role":"assistant","content":"there"}]"#
        ))
    );
}

#[tokio::test]
async fn prompt_cato_post_call_blocks_chat_completion() {
    let fixture = fixtures::serve_cato(200, CATO_BLOCK).await;
    let (live, _) = live_vendor("cato-post-block", &cato_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let mut response = value(CHAT_RESULT);
    let (status, detail) = http_plain_failure(
        live.post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
            .await,
    );
    assert_eq!(status, 400);
    assert_eq!(detail, "blocked by cato");
}

#[tokio::test]
async fn prompt_cato_post_call_allows_responses_api_object() {
    let fixture = fixtures::serve_cato(200, CATO_ALLOW).await;
    let (live, _) = live_vendor("cato-post-responses", &cato_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let mut response = value(
        r#"{"id":"r1","object":"response","output":[{"type":"message","content":[{"type":"output_text","text":"there"}]}]}"#,
    );
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, Some(response.clone()));
    assert_eq!(fixture.requests(), 1);
    assert_eq!(
        object(&fixture.recorded()[0].body).get("messages"),
        Some(&value(
            r#"[{"role":"user","content":"hello"},{"role":"assistant","content":"there"}]"#
        ))
    );
}

#[tokio::test]
async fn prompt_cato_post_call_leaves_other_response_objects_alone() {
    let fixture = fixtures::serve_cato(200, CATO_BLOCK).await;
    let (live, _) = live_vendor("cato-post-other", &cato_params(&fixture.base)).await;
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

fn assert_cato_stream_handshake(fixture: &fixtures::SocketFixture) {
    assert_eq!(fixture.path(), "/fw/v1/analyze/stream");
    assert_eq!(
        fixture.header("authorization").as_deref(),
        Some("Bearer cato-key")
    );
    assert_eq!(
        fixture.header("x-cato-litellm-hook").as_deref(),
        Some("output")
    );
    assert_eq!(
        fixture.header("x-cato-litellm-version").as_deref(),
        Some("1.105.1")
    );
    assert_eq!(
        fixture.header("x-cato-gateway-key-alias").as_deref(),
        Some("alias-1")
    );
    assert_eq!(
        fixture.header("x-cato-user-email").as_deref(),
        Some("user@example.com")
    );
}

#[tokio::test]
async fn prompt_cato_stream_inspects_chunks_and_returns_verified_frames() {
    let fixture = fixtures::serve_socket_frames(&[
        r#"{"verified_chunk":{"choices":[{"delta":{"content":"he"}}]}}"#,
        r#"{"done":true}"#,
    ])
    .await;
    let (live, _) = live_vendor("cato-stream-allow", &cato_params(&fixture.base)).await;
    let mut data = object(STREAM_DATA);
    let key = key_map(CALLER);
    let (outcome, collected) = run_stream(&live, &key, &mut data, chunk_items()).await;
    outcome.unwrap();
    assert_eq!(
        collected,
        vec![StreamItem::Json(value(
            r#"{"choices":[{"delta":{"content":"he"}}]}"#
        ))]
    );
    assert_cato_stream_handshake(&fixture);
    let received = fixture.received();
    assert_eq!(received.len(), 3);
    assert_eq!(object(&received[0]), object(FIRST_CHUNK));
    assert_eq!(object(&received[1]), object(SECOND_CHUNK));
    assert_eq!(received[2], r#"{"done": true}"#);
}

#[tokio::test]
async fn prompt_cato_stream_blocks_flagged_stream() {
    let fixture =
        fixtures::serve_socket_frames(&[r#"{"blocking_message":"blocked by cato"}"#]).await;
    let (live, _) = live_vendor("cato-stream-block", &cato_params(&fixture.base)).await;
    let mut data = object(STREAM_DATA);
    let key = key_map("{}");
    let (outcome, collected) = run_stream(&live, &key, &mut data, chunk_items()).await;
    let (status, detail) = http_plain_failure(outcome);
    assert_eq!(status, 500);
    assert_eq!(detail, "blocked by cato");
    assert!(collected.is_empty());
}

#[tokio::test]
async fn prompt_cato_stream_gate_off_forwards_without_connecting() {
    let fixture = fixtures::serve_socket_frames(&[]).await;
    let config = format!(
        r#"{{"guardrail":"cato_networks","mode":["post_call"],"default_on":false,"api_key":"cato-key","api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _) = live_vendor("cato-stream-off", &config).await;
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
async fn prompt_cato_build_reads_environment_fallback_and_trims_base() {
    let fixture = fixtures::serve_cato(200, CATO_ALLOW).await;
    let base = format!("{}/", fixture.base);
    let settings = env_ports(&[("CATO_API_KEY", "env-key"), ("CATO_API_BASE", &base)]);
    let (live, _) = live_with(
        settings,
        "cato-env",
        r#"{"guardrail":"cato_networks","mode":["pre_call"],"default_on":true}"#,
    )
    .await;
    let mut data = object(CHAT_DATA);
    run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/fw/v1/analyze");
    assert_eq!(requests[0].authorization.as_deref(), Some("Bearer env-key"));
}

#[tokio::test]
async fn prompt_cato_build_maps_startup_errors() {
    let (missing, _) = try_live(
        ports(),
        "cato-missing",
        r#"{"guardrail":"cato_networks","mode":["pre_call"],"default_on":true}"#,
    )
    .await;
    let Err(error) = missing else {
        panic!("expected the missing key to fail the build");
    };
    assert!(matches!(
        &error,
        ClassBuildError::PromptVendor(PromptVendorError::Cato(CatoError::MissingApiKey))
    ));
    assert!(!error.skips_startup());
    let (bad, _) = try_live(
        ports(),
        "cato-timeout",
        r#"{"guardrail":"cato_networks","mode":["pre_call"],"default_on":true,"api_key":"k","timeout":-1}"#,
    )
    .await;
    let Err(timeout_error) = bad else {
        panic!("expected the timeout to fail the build");
    };
    assert!(matches!(
        &timeout_error,
        ClassBuildError::PromptVendor(PromptVendorError::Cato(CatoError::TimeoutSetting { .. }))
    ));
    assert!(timeout_error.skips_startup());
}

#[tokio::test]
async fn prompt_cato_maps_upstream_status_to_http() {
    let fixture = fixtures::serve_cato(403, "{}").await;
    let (live, _) = live_vendor("cato-status", &cato_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let (status, detail) =
        http_plain_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 403);
    assert!(detail.contains("403"));
}
