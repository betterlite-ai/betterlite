#![cfg(test)]

mod support;

use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::proxy_hook_selection::LEGACY_RATE_LIMITING_VARIABLE;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::MinuteCounter;
use chrono::{Local, Timelike as _};
use tokio::time::sleep;

use self::support::{
    HELLO, boot, chat, count, hashed, header_text, key, provider_calls, settles_to, stop,
};

// hooks/__init__.py compares the lowercased value with "true"
const LEGACY: &[(&str, &str)] = &[(LEGACY_RATE_LIMITING_VARIABLE, "TRUE")];
const ANSWER: &str = r#"{"id":"chatcmpl-priority-parity","object":"chat.completion","created":1700000000,"model":"gpt-4o-mini-2024-07-18","choices":[{"index":0,"message":{"role":"assistant","content":"Hello."},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;
const FIRST_SESSION: &str = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Say hello."}],"metadata":{"session_id":"first-session"}}"#;
const SECOND_SESSION: &str = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Say hello."}],"metadata":{"session_id":"second-session"}}"#;
const FIRST_COUNT: &str = "{session_iterations:first-session}:count";
// the legacy minute key must not roll over between a call and its release
const LAST_SAFE_SECOND: u32 = 45;

// the oracle cases' deployment, with retries off so every refusal is the hook's
const CONFIG: &str = "general_settings:\n  master_key: sk-priority-master\nmodel_list:\n  - model_name: limited-chat\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: '{upstream}'\n      api_key: oracle-key\nrouter_settings:\n  num_retries: 0\n";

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
    let proxy = Box::pin(boot(CONFIG, LEGACY, auth, ANSWER)).await;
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
    assert_eq!(provider_calls(&proxy), 0);
    stop(&proxy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_completion_releases() {
    let auth = key(r#"{"max_parallel_requests":1}"#);
    let hash = hashed(&auth);
    let proxy = Box::pin(boot(CONFIG, LEGACY, auth, ANSWER)).await;
    let counter = format!("{hash}::{}::request_count", roomy_minute().await);
    let first = chat(&proxy, HELLO).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    // the success logger gives the slot back and charges the 7 tokens; the post-call header hook releases nothing
    let released = MinuteCounter {
        current_requests: 0_i64,
        current_tpm: 7_i64,
        current_rpm: 1_i64,
    };
    settles_to(&proxy, &counter, released).await;
    let next = chat(&proxy, HELLO).await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.text);
    assert_eq!(provider_calls(&proxy), 2);
    stop(&proxy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_rejections_keep_count() {
    let auth = key(r#"{"metadata":{"max_iterations":1}}"#);
    let proxy = Box::pin(boot(CONFIG, &[], auth, ANSWER)).await;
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
