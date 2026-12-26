#![cfg(test)]

use std::ptr::addr_eq;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::proxy_hook_selection::LEGACY_RATE_LIMITING_VARIABLE;
use betterlite_logging::registry::phases::CallbackPhase;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::MinuteCounter;
use chrono::{Local, Timelike as _};
use tokio::time::{sleep, timeout};

use crate::app::callbacks::hooks::rate_limit::v3::CLASS_NAME;
use crate::app::inference::tests::booted_proxy::{
    ANSWER, CONFIG, HELLO, POLL, Proxy, Stored, answering, boot, chat, count, hashed, header_text,
    key, provider_calls, settles_to, stop,
};
use crate::proxy_logging::state::callbacks::callbacks;

// hooks/__init__.py compares the lowercased value with "true"
const LEGACY: &[(&str, &str)] = &[(LEGACY_RATE_LIMITING_VARIABLE, "TrUe")];
const FIRST_SESSION: &str = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Say hello."}],"metadata":{"session_id":"first-session"}}"#;
const SECOND_SESSION: &str = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Say hello."}],"metadata":{"session_id":"second-session"}}"#;
const FIRST_COUNT: &str = "{session_iterations:first-session}:count";
// the legacy minute key must not roll over between a call and its release
const LAST_SAFE_SECOND: u32 = 45;
const MODEL_TOKENS: &str = "{model_saturation_check:limited-chat}:tokens";
const DEFAULT_TOKENS: &str = "{priority_model:limited-chat:default_pool}:tokens";
const PRIORITY: &str = "x-litellm-priority";
const VERSION: &str = "x-litellm-rate-limiter-version";

// precise_minute as the legacy handler formats it, from a moment with at least 15 seconds left in the minute
async fn roomy_minute() -> String {
    let second = Local::now().second();
    if second > LAST_SAFE_SECOND {
        let rest = 61_u32.saturating_sub(second);
        sleep(Duration::from_secs(u64::from(rest))).await;
    }
    Local::now().format("%Y-%m-%d-%H-%M").to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_time_header() {
    let auth = key(r#"{"max_parallel_requests":0}"#);
    let proxy = Box::pin(boot(CONFIG, LEGACY, auth, answering(ANSWER))).await;
    let refused = chat(&proxy, HELLO).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text
    );
    // retry-after counts the seconds to the next local minute
    let header = header_text(&refused, "retry-after").unwrap();
    let seconds: f64 = header.parse().unwrap();
    assert!(seconds > 0.0_f64, "{header}");
    assert!(seconds <= 60.0_f64, "{header}");
    assert_eq!(header_text(&refused, "reset_at"), None);
    assert_eq!(provider_calls(&proxy), 0);
    stop(&proxy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_completion_releases() {
    let auth = key(r#"{"max_parallel_requests":1}"#);
    let hash = hashed(&auth);
    let proxy = Box::pin(boot(CONFIG, LEGACY, auth, answering(ANSWER))).await;
    let counter = format!("{hash}::{}::request_count", roomy_minute().await);
    let first = chat(&proxy, HELLO).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    // the success logger gives the slot back and charges the 7 tokens; the post-call header hook releases nothing
    let released = MinuteCounter {
        current_requests: 0_i64,
        current_tpm: 7_i64,
        current_rpm: 1_i64,
    };
    settles_to(&proxy, &counter, Stored::Minute(released)).await;
    let next = chat(&proxy, HELLO).await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.text);
    let twice = MinuteCounter {
        current_requests: 0,
        current_tpm: 14,
        current_rpm: 2,
    };
    settles_to(&proxy, &counter, Stored::Minute(twice)).await;
    assert_eq!(provider_calls(&proxy), 2);
    stop(&proxy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_tokens_before_requests() {
    let config = CONFIG.replace(
        "router_settings:",
        "      tpm: 0\n      rpm: 0\nlitellm_settings:\n  callbacks: [dynamic_rate_limiter]\nrouter_settings:",
    );
    let proxy = Box::pin(boot(&config, &[], key("{}"), answering(ANSWER))).await;
    let refused = chat(&proxy, HELLO).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text
    );
    // Both dimensions give the same HTTP code and only the detail names the first one checked.
    assert!(
        refused.text.contains("over available TPM=0"),
        "{}",
        refused.text
    );
    assert_eq!(provider_calls(&proxy), 0);
    stop(&proxy).await;
}

async fn assert_single_handler(proxy: &Proxy) {
    let shared = &proxy.state.shared;
    let hooks = callbacks(&shared.proxy_logging).await;
    let mut dynamic = hooks.iter().filter(|hook| hook.class_name() == CLASS_NAME);
    let installed = dynamic.next().unwrap();
    assert!(dynamic.next().is_none());
    let loggers = shared
        .callbacks
        .read()
        .unwrap()
        .loggers(CallbackPhase::Success);
    let mut success = loggers
        .iter()
        .filter(|logger| logger.callback_name() == CLASS_NAME);
    let logger = success.next().unwrap();
    assert!(success.next().is_none());
    assert!(addr_eq(Arc::as_ptr(installed), Arc::as_ptr(logger)));
}

async fn wait_for_dynamic_success(proxy: &Proxy) {
    // The tracker also owns shutdown waiters. The stash closes after both the hook and logger finish.
    let stashes = &proxy.state.shared.proxy_logging.dynamic_stashes;
    timeout(Duration::from_secs(10), async {
        while !stashes.is_empty() {
            sleep(POLL).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_callback_shares_state() {
    let config = CONFIG
        .replace("model_list:", "  token_rate_limit_type: output\nmodel_list:")
        .replace("router_settings:", "      tpm: 3\nlitellm_settings:\n  callbacks: [dynamic_rate_limiter_v3]\nrouter_settings:");
    let proxy = Box::pin(boot(&config, &[], key("{}"), answering(ANSWER))).await;
    assert_single_handler(&proxy).await;
    let first = chat(&proxy, HELLO).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    assert_eq!(header_text(&first, PRIORITY), Some("default"));
    assert_eq!(header_text(&first, VERSION), Some("v3"));
    assert_eq!(
        header_text(
            &first,
            "x-ratelimit-model_saturation_check-remaining-tokens"
        ),
        Some("3")
    );
    wait_for_dynamic_success(&proxy).await;
    assert_eq!(count(&proxy, MODEL_TOKENS).await, Some(4_i64));
    assert_eq!(count(&proxy, DEFAULT_TOKENS).await, Some(4_i64));
    let refused = chat(&proxy, HELLO).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text
    );
    assert_eq!(header_text(&refused, "rate_limit_type"), Some("tokens"));
    assert_eq!(header_text(&refused, "retry-after"), Some("60"));
    assert_eq!(header_text(&refused, PRIORITY), Some("default"));
    assert_eq!(header_text(&refused, "x-litellm-saturation"), None);
    assert_eq!(provider_calls(&proxy), 1);
    assert_eq!(count(&proxy, MODEL_TOKENS).await, Some(4_i64));
    stop(&proxy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_priority_and_key_charge() {
    let config = CONFIG.replace(
        "router_settings:",
        "      rpm: 4
      tpm: 100
litellm_settings:
  callbacks: [dynamic_rate_limiter_v3]
  priority_reservation: {low: 0.25, high: 0.75}
  priority_reservation_settings: {saturation_threshold: 0.0}
router_settings:",
    );
    let auth = key(
        r#"{"team_id":"priority-team","team_metadata":{"priority":"high"},"metadata":{"priority":"low"}}"#,
    );
    let proxy = Box::pin(boot(&config, &[], auth, answering(ANSWER))).await;
    let first = chat(&proxy, HELLO).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    assert_eq!(header_text(&first, PRIORITY), Some("high"));
    assert_eq!(header_text(&first, VERSION), Some("v3"));
    assert_eq!(
        header_text(&first, "x-ratelimit-priority_model-limit-requests"),
        Some("3")
    );
    wait_for_dynamic_success(&proxy).await;
    let high_requests = count(&proxy, "{priority_model:limited-chat:high}:requests").await;
    let low_requests = count(&proxy, "{priority_model:limited-chat:low}:requests").await;
    assert_eq!(high_requests, Some(1_i64));
    assert_eq!(low_requests, None);
    let high_tokens = count(&proxy, "{priority_model:limited-chat:high}:tokens").await;
    let low_tokens = count(&proxy, "{priority_model:limited-chat:low}:tokens").await;
    assert_eq!(high_tokens, Some(0_i64));
    assert_eq!(low_tokens, Some(7_i64));
    assert_eq!(count(&proxy, MODEL_TOKENS).await, Some(7_i64));
    assert_eq!(count(&proxy, DEFAULT_TOKENS).await, None);
    assert_eq!(provider_calls(&proxy), 1);
    stop(&proxy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_rejections_keep_count() {
    let auth = key(r#"{"metadata":{"max_iterations":1}}"#);
    let proxy = Box::pin(boot(CONFIG, &[], auth, answering(ANSWER))).await;
    assert_eq!(chat(&proxy, FIRST_SESSION).await.status, StatusCode::OK);
    let refused = chat(&proxy, FIRST_SESSION).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text
    );
    // the count rises before the check, so a refused attempt stays counted and a retry cannot win the slot back
    assert_eq!(count(&proxy, FIRST_COUNT).await, Some(2_i64));
    let retried = chat(&proxy, FIRST_SESSION).await;
    assert_eq!(retried.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(count(&proxy, FIRST_COUNT).await, Some(3_i64));
    // only the exhausted session is refused, and a call without a session passes
    assert_eq!(chat(&proxy, SECOND_SESSION).await.status, StatusCode::OK);
    let second = count(&proxy, "{session_iterations:second-session}:count").await;
    assert_eq!(second, Some(1_i64));
    assert_eq!(chat(&proxy, HELLO).await.status, StatusCode::OK);
    assert_eq!(provider_calls(&proxy), 3);
    stop(&proxy).await;
}
