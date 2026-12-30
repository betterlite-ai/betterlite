use std::time::Duration;

use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::lasso::ConversationCache as _;
use tokio::time::advance;

use super::super::lasso::MemoryCache;
use super::fixtures;
use super::test_ports::{env_ports, key, live_vendor, live_with};
use super::vendor_support::{
    CHAT_RESULT, detail_text, http_failure, http_plain_failure, object, run_pre, value,
};

const LASSO_ALLOW: &str = r#"{"violations_detected":false}"#;
const LASSO_BLOCK: &str = r#"{"violations_detected":true,"deputies":{"pii":true},"findings":{"pii":[{"action":"BLOCK"}]}}"#;

fn lasso_params(base: &str) -> String {
    format!(
        r#"{{"guardrail":"lasso","mode":["pre_call","during_call","post_call"],"default_on":true,"api_key":"lasso-key","api_base":"{base}"}}"#
    )
}

fn call_data(call_id: &str) -> Object {
    object(&format!(
        r#"{{"model":"gpt","messages":[{{"role":"user","content":"hello"}}],"litellm_call_id":"{call_id}"}}"#
    ))
}

#[tokio::test]
async fn detect_lasso_pre_call_allows_and_sends_prompt_payload() {
    let fixture = fixtures::serve_lasso(200, LASSO_ALLOW).await;
    let (live, _) = live_vendor("lasso-pre-allow", &lasso_params(&fixture.base)).await;
    let mut data = call_data("call-1");
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert!(returned.contains_key("messages"));
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/classify");
    assert_eq!(requests[0].header("lasso-api-key"), Some("lasso-key"));
    let conversation = requests[0]
        .header("lasso-conversation-id")
        .unwrap()
        .to_owned();
    assert_eq!(conversation.len(), 26);
    assert!(
        conversation
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
    );
    let body = object(&requests[0].body);
    assert_eq!(body.get("messageType"), Some(&value(r#""PROMPT""#)));
    assert_eq!(
        body.get("sessionId"),
        Some(&value(&format!(r#""{conversation}""#)))
    );
    assert_eq!(body.get("source"), Some(&value(r#"{"type":"litellm"}"#)));
    assert!(!body.contains_key("userId"));
}

#[tokio::test]
async fn detect_lasso_pre_call_blocks_violation_with_detail() {
    let fixture = fixtures::serve_lasso(200, LASSO_BLOCK).await;
    let (live, _) = live_vendor("lasso-pre-block", &lasso_params(&fixture.base)).await;
    let mut data = call_data("call-1");
    let (status, detail) = http_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Violated Lasso guardrail policy")
    );
    assert_eq!(
        detail_text(&detail, "detection_message"),
        Some("Blocking violations detected: pii")
    );
    assert!(detail.contains_key("lasso_response"));
}

#[tokio::test]
async fn detect_lasso_moderation_allows_and_blocks() {
    let allow = fixtures::serve_lasso(200, LASSO_ALLOW).await;
    let (live, _) = live_vendor("lasso-mod-allow", &lasso_params(&allow.base)).await;
    let mut data = call_data("call-1");
    live.moderation(Some(&key("{}")), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(allow.requests(), 1);
    let body = object(&allow.recorded()[0].body);
    assert_eq!(body.get("messageType"), Some(&value(r#""PROMPT""#)));

    let block = fixtures::serve_lasso(200, LASSO_BLOCK).await;
    let (block_live, _) = live_vendor("lasso-mod-block", &lasso_params(&block.base)).await;
    let mut block_data = call_data("call-1");
    let (status, _detail) = http_failure(
        block_live
            .moderation(Some(&key("{}")), &mut block_data, "completion")
            .await,
    );
    assert_eq!(status, 400);
}

#[tokio::test]
async fn detect_lasso_post_call_reuses_conversation_and_sends_completion() {
    let fixture = fixtures::serve_lasso(200, LASSO_ALLOW).await;
    let (live, _) = live_vendor("lasso-post", &lasso_params(&fixture.base)).await;
    let mut data = call_data("call-1");
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert!(returned.contains_key("messages"));
    let mut response = value(CHAT_RESULT);
    let post_returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(post_returned, Some(response.clone()));
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 2);
    let pre = object(&requests[0].body);
    let post = object(&requests[1].body);
    assert_eq!(pre.get("sessionId"), post.get("sessionId"));
    assert_eq!(
        requests[0].header("lasso-conversation-id"),
        requests[1].header("lasso-conversation-id")
    );
    assert_eq!(post.get("messageType"), Some(&value(r#""COMPLETION""#)));
    assert!(requests[1].body.contains("there"));

    let mut other = call_data("call-2");
    let other_returned = run_pre(&live, &key("{}"), &mut other, "completion")
        .await
        .unwrap();
    assert!(other_returned.contains_key("messages"));
    let third = object(&fixture.recorded()[2].body);
    assert_ne!(pre.get("sessionId"), third.get("sessionId"));
}

#[tokio::test]
async fn detect_lasso_post_call_blocks_violation() {
    let fixture = fixtures::serve_lasso(200, LASSO_BLOCK).await;
    let (live, _) = live_vendor("lasso-post-block", &lasso_params(&fixture.base)).await;
    let mut data = call_data("call-1");
    let mut response = value(CHAT_RESULT);
    let (status, detail) = http_failure(
        live.post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
            .await,
    );
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Violated Lasso guardrail policy")
    );
}

#[tokio::test]
async fn detect_lasso_post_call_leaves_unexpected_response_alone() {
    let fixture = fixtures::serve_lasso(200, LASSO_BLOCK).await;
    let (live, _) = live_vendor("lasso-unexpected", &lasso_params(&fixture.base)).await;
    let mut data = call_data("call-1");
    let mut response = value(r#"{"id":"r1","object":"text_completion"}"#);
    let before = response.clone();
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, Some(before));
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn detect_lasso_gate_off_skips_pre_and_post_requests() {
    let fixture = fixtures::serve_lasso(200, LASSO_BLOCK).await;
    let params = format!(
        r#"{{"guardrail":"lasso","mode":["pre_call","during_call","post_call"],"default_on":false,"api_key":"lasso-key","api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _) = live_vendor("lasso-gated", &params).await;
    let mut data = call_data("call-1");
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(returned, data);
    let mut response = value(CHAT_RESULT);
    let post = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(post, Some(response.clone()));
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn detect_lasso_reads_environment_fallbacks() {
    let fixture = fixtures::serve_lasso(200, LASSO_ALLOW).await;
    let settings = env_ports(&[
        ("LASSO_API_KEY", "env-key"),
        ("LASSO_API_BASE", &fixture.base),
        ("LASSO_USER_ID", "env-user"),
        ("LASSO_CONVERSATION_ID", "env-conv"),
    ]);
    let (live, _) = live_with(
        settings,
        "lasso-env",
        r#"{"guardrail":"lasso","mode":["pre_call"],"default_on":true}"#,
    )
    .await;
    let mut data = call_data("call-1");
    run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("lasso-api-key"), Some("env-key"));
    assert_eq!(requests[0].header("lasso-user-id"), Some("env-user"));
    assert_eq!(
        requests[0].header("lasso-conversation-id"),
        Some("env-conv")
    );
    let body = object(&requests[0].body);
    assert_eq!(body.get("sessionId"), Some(&value(r#""env-conv""#)));
    assert_eq!(body.get("userId"), Some(&value(r#""env-user""#)));
}

#[tokio::test]
async fn detect_lasso_raw_values_override_env_and_empty_raw_falls_back() {
    let fixture = fixtures::serve_lasso(200, LASSO_ALLOW).await;
    let settings = env_ports(&[
        ("LASSO_API_KEY", "env-key"),
        ("LASSO_API_BASE", &fixture.base),
        ("LASSO_USER_ID", "env-user"),
        ("LASSO_CONVERSATION_ID", "env-conv"),
    ]);
    let config = format!(
        r#"{{"guardrail":"lasso","mode":["pre_call"],"default_on":true,"api_base":"{}","lasso_user_id":"raw-user","lasso_conversation_id":""}}"#,
        fixture.base
    );
    let (live, _) = live_with(settings, "lasso-raw", &config).await;
    let mut data = call_data("call-1");
    run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("lasso-api-key"), Some("env-key"));
    assert_eq!(requests[0].header("lasso-user-id"), Some("raw-user"));
    assert_eq!(
        requests[0].header("lasso-conversation-id"),
        Some("env-conv")
    );
}

#[tokio::test]
async fn detect_lasso_maps_invalid_call_id_and_upstream_status_to_http() {
    let fixture = fixtures::serve_lasso(500, "{}").await;
    let (live, _) = live_vendor("lasso-status", &lasso_params(&fixture.base)).await;
    let mut data = call_data("call-1");
    let (status, detail) =
        http_plain_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 500);
    assert_eq!(detail, "API error: 500");

    let ok = fixtures::serve_lasso(200, LASSO_ALLOW).await;
    let (bad_live, _) = live_vendor("lasso-bad-id", &lasso_params(&ok.base)).await;
    let mut bad_data = object(
        r#"{"model":"gpt","messages":[{"role":"user","content":"hello"}],"litellm_call_id":7}"#,
    );
    let (bad_status, bad_detail) =
        http_plain_failure(run_pre(&bad_live, &key("{}"), &mut bad_data, "completion").await);
    assert_eq!(bad_status, 500);
    assert!(bad_detail.contains("litellm_call_id"));
    assert_eq!(ok.requests(), 0);
}

#[tokio::test(start_paused = true)]
async fn detect_lasso_memory_cache_expires_entries_and_caps_size() {
    let cache = MemoryCache::default();
    cache
        .set_cache("expiring", "value", Duration::from_millis(100))
        .unwrap();
    advance(Duration::from_millis(99)).await;
    assert_eq!(
        cache.get_cache("expiring").unwrap(),
        Some("value".to_owned())
    );
    advance(Duration::from_millis(1)).await;
    assert_eq!(cache.get_cache("expiring").unwrap(), None);

    let ttl = Duration::from_secs(60);
    (0..205_usize).for_each(|index| {
        let inserted = format!("key-{index}");
        cache.set_cache(&inserted, "value", ttl).unwrap();
    });
    (0..5_usize).for_each(|ordinal| {
        let evicted = format!("key-{ordinal}");
        assert_eq!(cache.get_cache(&evicted).unwrap(), None);
    });
    assert_eq!(cache.get_cache("key-5").unwrap(), Some("value".to_owned()));
    assert_eq!(
        cache.get_cache("key-204").unwrap(),
        Some("value".to_owned())
    );
}
