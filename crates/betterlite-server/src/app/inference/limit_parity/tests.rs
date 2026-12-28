#![cfg(test)]

mod child;
mod gateway;
mod providers;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::proxy_hook_selection::LEGACY_RATE_LIMITING_VARIABLE;
use betterlite_config::sections::rate_limit_usage::TokenRateLimitType;
use betterlite_rate_limit::limiter_records::{
    CacheCounterValue, RateLimitType, create_rate_limit_keys,
};
use betterlite_rate_limit::rate_limit_window_store::CounterCache as _;
use betterlite_rate_limit::token_adjustments::store::UsageIncrements as _;
use chrono::{NaiveDateTime, Utc};
use futures_util::StreamExt as _;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::time::timeout;

use self::child::Child;
use self::gateway::Gateway;
use self::providers::{First, Hold, compaction_provider, first_then_answer, streamed_provider};
use crate::app::inference::router_completion::tests::install_router;
use crate::app::inference::tests::booted_proxy::{
    ANSWER, Answer, CHAT, CONFIG, HELLO, answering, count, hashed, header_text, key, open,
    provider_calls, read,
};
use crate::budget_services::tests::support::cache;
use crate::proxy_logging::adapters::limiter::legacy::slot::InstalledLimiter;
use crate::proxy_logging::adapters::limiter::{legacy, shared};
use crate::proxy_logging::state::callbacks::get_proxy_hook;
use crate::proxy_logging::state::listed_callbacks;
use crate::proxy_logging::v3_limiter::caches::UsageCachePorts;

const WAIT: Duration = Duration::from_secs(10);
const SINGLE_SLOT: &str = r#"{"max_parallel_requests":1}"#;
const REMAINING_TOKENS: &str = "x-ratelimit-api_key-remaining-tokens";
const UNRESERVED: &[(&str, &str)] = &[("LITELLM_TPM_TOKEN_RESERVATION_ENABLED", "false")];
const STREAM: &str = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Say hello."}],"stream":true,"stream_options":{"include_usage":true}}"#;
const PARENT: &str = "parent-call";
const RESET_FORMAT: &str = "%Y-%m-%d %H:%M:%S";
const MESSAGES: &str = "/v1/messages";
// the oracle case's two aliases, with summary-chat as compact_20260112's summary model
const SUMMARY_CONFIG: &str = "general_settings:\n  master_key: sk-priority-master\n  context_management_summary_model: summary-chat\n  context_management_summary_max_tokens: 16\nlitellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\nmodel_list:\n  - model_name: limited-chat\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: '{{upstream}}'\n      api_key: oracle-key\n  - model_name: summary-chat\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: '{{upstream}}'\n      api_key: oracle-key\nrouter_settings:\n  num_retries: 0\n";
// about 120000 tokens, as the gateway's own compaction test sends, far past 50000, the smallest trigger compact_20260112 accepts
const HISTORY_REPEATS: usize = 60_000;
const COMPACTION: &str = r#"{"model":"limited-chat","max_tokens":32,"context_management":{"edits":[{"type":"compact_20260112","trigger":{"type":"input_tokens","value":50000}}]},"messages":[{"role":"user","content":"{{history}}"},{"role":"assistant","content":"Noted."},{"role":"user","content":"What did I say?"}]}"#;
const SUMMARY_CHAT: &str =
    r#"{"model":"summary-chat","messages":[{"role":"user","content":"Say hello."}]}"#;
const IN_SESSION: &str = r#"{"model":"limited-chat","messages":[{"role":"user","content":"In the session."}],"max_tokens":150,"metadata":{"session_id":"refused-session"}}"#;
const OVER_BUDGET: &str = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Too large."}],"max_tokens":201}"#;
const WITHOUT_SESSION: &str = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Without a session."}],"max_tokens":150}"#;

// which handler startup put in the one parallel_request_limiter slot
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Selected {
    V3,
    Legacy,
}

fn remaining_tokens(answer: &Answer) -> i64 {
    header_text(answer, REMAINING_TOKENS)
        .unwrap()
        .parse()
        .unwrap()
}

// The signed 64-bit range includes -2^63 and excludes +2^63.
const OVERFLOW: f64 = f64::from_bits(0x43e0_0000_0000_0000);
const MIN_I64_FLOAT: f64 = f64::from_bits(0xc3e0_0000_0000_0000);

#[rstest]
#[case::zero(0.0_f64, CacheCounterValue::Int(0))]
#[case::whole(7.0_f64, CacheCounterValue::Int(7))]
#[case::negative(-2.0_f64, CacheCounterValue::Int(-2))]
#[case::negative_overflow(MIN_I64_FLOAT, CacheCounterValue::Int(i64::MIN))]
#[case::fractional(1.5_f64, CacheCounterValue::Float(1.5_f64))]
#[case::positive_overflow(OVERFLOW, CacheCounterValue::Float(OVERFLOW))]
#[tokio::test]
async fn settled_counters_preserve_fractions_and_overflow(
    #[case] amount: f64,
    #[case] expected: CacheCounterValue,
) {
    let ports = UsageCachePorts { cache: cache() };
    let keys = [String::from("tokens")];
    ports.set_local_counter("tokens", amount, Some(60)).await;
    assert_eq!(ports.get_cache("tokens", true).await, Some(expected));
    assert_eq!(
        ports.batch_get_cache(&keys, true).await,
        Some(vec![Some(CacheCounterValue::Float(amount))])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_request_releases_slot() {
    let hold = Hold::default();
    let upstream = first_then_answer(First::Held(hold.clone()));
    let app = Gateway::start(CONFIG, &[], key(SINGLE_SLOT), upstream).await;
    let pending = app.hold_parent(&hold).await;
    app.refused("max_parallel_requests").await;
    assert_eq!(provider_calls(&app.proxy), 1);
    hold.finish(pending).await;
    app.send(HELLO, StatusCode::OK).await;
    assert_eq!(provider_calls(&app.proxy), 2);
    app.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_stream_releases() {
    let hold = Hold::default();
    let upstream = first_then_answer(First::Stream(hold.clone()));
    let app = Gateway::start(CONFIG, &[], key(SINGLE_SLOT), upstream).await;
    let response = timeout(WAIT, open(app.proxy.router.clone(), CHAT, STREAM))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut frames = response.into_body().into_data_stream();
    let started = timeout(WAIT, frames.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!started.is_empty());
    timeout(WAIT, hold.arrived.notified()).await.unwrap();
    app.refused("max_parallel_requests").await;
    assert_eq!(provider_calls(&app.proxy), 1);
    // Keep the provider stalled until the next admission to distinguish a disconnect from normal completion.
    drop(frames);
    app.drain_requests().await;
    app.send(HELLO, StatusCode::OK).await;
    hold.release.notify_one();
    assert_eq!(provider_calls(&app.proxy), 2);
    app.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_settles_before_next_call() {
    let auth = key(r#"{"tpm_limit":60}"#);
    let tokens = create_rate_limit_keys("api_key", &hashed(&auth), RateLimitType::Tokens);
    let reserved = Gateway::start(CONFIG, &[], auth, answering(ANSWER)).await;
    let first = reserved.send(HELLO, StatusCode::OK).await;
    let reservation = 60_i64.checked_sub(remaining_tokens(&first)).unwrap();
    assert!(reservation > 7);
    reserved.check_charge(&tokens, 7).await;
    let next = reserved.send(HELLO, StatusCode::OK).await;
    // The prompts reserve equal amounts. Only the first answer's actual cost survives.
    let spent = remaining_tokens(&first).checked_sub(remaining_tokens(&next));
    assert_eq!(spent, Some(7_i64));
    reserved.check_charge(&tokens, 14).await;
    assert_eq!(provider_calls(&reserved.proxy), 2);
    reserved.shutdown().await;

    let unreserved_key = key(r#"{"tpm_limit":5}"#);
    let unreserved_tokens =
        create_rate_limit_keys("api_key", &hashed(&unreserved_key), RateLimitType::Tokens);
    let unreserved = Gateway::start(CONFIG, UNRESERVED, unreserved_key, answering(ANSWER)).await;
    // With no reservation, windowed admission increments once before logging adds the seven actual tokens.
    let admitted = unreserved.send(HELLO, StatusCode::OK).await;
    assert_eq!(remaining_tokens(&admitted), 4);
    unreserved.check_charge(&unreserved_tokens, 8).await;
    unreserved.refused("tokens").await;
    assert_eq!(provider_calls(&unreserved.proxy), 1);
    unreserved.shutdown().await;
}

#[rstest]
#[case::reserved(&[], r#"{"tpm_limit":16}"#, 12_i64)]
#[case::unreserved(UNRESERVED, r#"{"tpm_limit":10}"#, 13_i64)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_usage_is_settled(
    #[case] environment: &[(&str, &str)],
    #[case] fields: &str,
    #[case] settled: i64,
) {
    let auth = key(fields);
    let tokens = create_rate_limit_keys("api_key", &hashed(&auth), RateLimitType::Tokens);
    let app = Gateway::start(CONFIG, environment, auth, streamed_provider()).await;
    let streamed = app.send(STREAM, StatusCode::OK).await;
    assert!(
        streamed.text.contains(r#""total_tokens":12"#),
        "{}",
        streamed.text
    );
    assert!(streamed.text.contains("[DONE]"), "{}", streamed.text);
    app.check_charge(&tokens, settled).await;
    // A second reservation exceeds 16. Without reservations the first stream alone exceeds 10.
    app.refused("tokens").await;
    assert_eq!(provider_calls(&app.proxy), 1);
    app.shutdown().await;
    assert_eq!(count(&app.proxy, &tokens).await, Some(settled));
}

#[rstest]
#[case::absent(&[], Selected::V3)]
#[case::empty(&[(LEGACY_RATE_LIMITING_VARIABLE, "")], Selected::V3)]
#[case::one(&[(LEGACY_RATE_LIMITING_VARIABLE, "1")], Selected::V3)]
#[case::padded(&[(LEGACY_RATE_LIMITING_VARIABLE, "true ")], Selected::V3)]
#[case::upper_true(&[(LEGACY_RATE_LIMITING_VARIABLE, "TRUE")], Selected::Legacy)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selection_and_header_contracts(
    #[case] environment: &[(&str, &str)],
    #[case] expected: Selected,
) {
    let auth = match expected {
        Selected::V3 => key(r#"{"rpm_limit":1}"#),
        // A zero limit is deterministic even when requests straddle a local minute.
        Selected::Legacy => key(r#"{"max_parallel_requests":0}"#),
    };
    let app = Gateway::start(CONFIG, environment, auth, answering(ANSWER)).await;
    check_registration(&app, expected);
    match expected {
        Selected::V3 => check_v3_headers(&app).await,
        Selected::Legacy => {
            let refused = app.send(HELLO, StatusCode::TOO_MANY_REQUESTS).await;
            let retry: Decimal = header_text(&refused, "retry-after")
                .unwrap()
                .parse()
                .unwrap();
            assert!(
                retry > Decimal::ZERO && retry <= Decimal::from(60_u32),
                "{retry}"
            );
            assert_eq!(header_text(&refused, "reset_at"), None);
            assert_eq!(provider_calls(&app.proxy), 0);
        }
    }
    app.shutdown().await;
}

async fn check_v3_headers(app: &Gateway) {
    let served = app.send(HELLO, StatusCode::OK).await;
    assert_eq!(
        header_text(&served, "x-ratelimit-api_key-limit-requests"),
        Some("1")
    );
    assert_eq!(
        header_text(&served, "x-ratelimit-api_key-remaining-requests"),
        Some("0")
    );
    assert_eq!(header_text(&served, "x-ratelimit-limit-requests"), None);
    let before = Utc::now().timestamp();
    let refused = app.refused("requests").await;
    check_reset(&refused, before);
    assert_eq!(provider_calls(&app.proxy), 1);
}

fn check_registration(app: &Gateway, expected: Selected) {
    let state = &app.proxy.state;
    let sections = &state.config.sections;
    let defaults = sections.rate_limiter_settings;
    assert!(!defaults.fail_closed);
    assert!(defaults.tpm_reservation_enabled);
    assert_eq!(defaults.window_size, 60);
    assert_eq!(
        sections.rate_limit_usage.token_rate_limit_type,
        TokenRateLimitType::Total
    );
    let logging = &state.shared.proxy_logging;
    let mapped = get_proxy_hook(logging, "parallel_request_limiter").unwrap();
    let (selected, installed) = match logging.limiter.inner.get().unwrap() {
        InstalledLimiter::V3(set) => {
            assert_eq!(set.limiter.assembly.settings, defaults);
            (Selected::V3, &set.callbacks.proxy_hook)
        }
        InstalledLimiter::Legacy(set) => (Selected::Legacy, &set.proxy_hook),
    };
    assert_eq!(selected, expected);
    assert!(Arc::ptr_eq(&mapped, installed));
    let registered = listed_callbacks(logging);
    let mut limiters = registered
        .iter()
        .filter(|hook| matches!(hook.class_name(), shared::CLASS_NAME | legacy::CLASS_NAME));
    assert!(Arc::ptr_eq(limiters.next().unwrap(), &mapped));
    assert!(limiters.next().is_none());
}

fn check_reset(refused: &Answer, before: i64) {
    assert_eq!(header_text(refused, "retry-after"), Some("60"));
    let reset = header_text(refused, "reset_at").unwrap();
    let moment = reset.strip_suffix(" UTC").unwrap();
    let end = NaiveDateTime::parse_from_str(moment, RESET_FORMAT).unwrap();
    assert_eq!(end.format(RESET_FORMAT).to_string(), moment);
    let issued = end.and_utc().timestamp().checked_sub(60).unwrap();
    assert!(
        (before..=Utc::now().timestamp()).contains(&issued),
        "{reset}"
    );
}

#[rstest]
#[case::logger(Child::Logger)]
#[case::parent_stash(Child::ParentStash)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_keeps_parent_stash(#[case] child: Child) {
    let hold = Hold::default();
    let auth = key(r#"{"max_parallel_requests":1,"tpm_limit":1000}"#);
    let hash = hashed(&auth);
    let tokens = create_rate_limit_keys("api_key", &hash, RateLimitType::Tokens);
    let provider = first_then_answer(First::Held(hold.clone()));
    let app = Gateway::start(CONFIG, &[], auth, provider).await;
    let parent = app.hold_parent(&hold).await;
    let reserved = count(&app.proxy, &tokens).await.unwrap();
    assert!(reserved > 20);
    let set = app.proxy.state.shared.proxy_logging.limiter.get().unwrap();
    let slot = set.stashes.slot(Some(PARENT));
    let stash = slot.for_call(Some(PARENT)).unwrap();
    assert!(!stash.answers_call(Some(child::CALL)));
    timeout(WAIT, child.charge(set, &slot, hash)).await.unwrap();
    assert_eq!(count(&app.proxy, &tokens).await, reserved.checked_add(20));
    let (parent_tokens, slot_held, reservation_released) = {
        let state = stash.state.lock().unwrap();
        (
            state.reserved_tokens,
            state.parallel_slot.is_some(),
            state.reservation_released,
        )
    };
    assert_eq!(parent_tokens, reserved);
    assert!(slot_held);
    assert!(!reservation_released);
    app.refused("max_parallel_requests").await;
    hold.finish(parent).await;
    app.check_charge(&tokens, 27).await;
    assert!(set.stashes.slot(Some(PARENT)).get().is_none());
    assert_eq!(provider_calls(&app.proxy), 1);
    app.shutdown().await;
}

#[rstest]
#[case::session(IN_SESSION, Some(1_i64))]
#[case::reservation(OVER_BUDGET, None)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_rejection_refunds(#[case] body: &str, #[case] session_count: Option<i64>) {
    let auth = key(
        r#"{"max_parallel_requests":1,"rpm_limit":2,"tpm_limit":200,"metadata":{"max_iterations":0}}"#,
    );
    let tokens = create_rate_limit_keys("api_key", &hashed(&auth), RateLimitType::Tokens);
    let app = Gateway::start(CONFIG, &[], auth, answering(ANSWER)).await;
    let refused = app.send(body, StatusCode::TOO_MANY_REQUESTS).await;
    if session_count.is_none() {
        assert_eq!(header_text(&refused, "rate_limit_type"), Some("tokens"));
    }
    let iterations = count(&app.proxy, "{session_iterations:refused-session}:count").await;
    assert_eq!(iterations, session_count);
    app.check_charge(&tokens, 0).await;
    assert_eq!(provider_calls(&app.proxy), 0);
    // Either an occupied slot or a leaked 150-token reservation would now prevent admission.
    let admitted = app.send(WITHOUT_SESSION, StatusCode::OK).await;
    assert_eq!(
        header_text(&admitted, "x-ratelimit-api_key-remaining-requests"),
        Some("0")
    );
    app.check_charge(&tokens, 7).await;
    // Refunding tokens and concurrency does not refund the first request's RPM charge.
    app.refused("requests").await;
    assert_eq!(provider_calls(&app.proxy), 1);
    app.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn summary_usage_is_charged() {
    let auth = key(r#"{"metadata":{"model_tpm_limit":{"summary-chat":20}}}"#);
    let scope = format!("{}:summary-chat", hashed(&auth));
    let summary_tokens = create_rate_limit_keys("model_per_key", &scope, RateLimitType::Tokens);
    let output_caps = Arc::new(Mutex::new(Vec::new()));
    let app = Gateway::start(
        SUMMARY_CONFIG,
        UNRESERVED,
        auth,
        compaction_provider(Arc::clone(&output_caps)),
    )
    .await;
    assert!(install_router(&app.proxy.state, false));
    let body = COMPACTION.replace("{{history}}", &"hello world ".repeat(HISTORY_REPEATS));
    let compacted = timeout(Duration::from_secs(60), async {
        read(open(app.proxy.router.clone(), MESSAGES, &body).await).await
    })
    .await
    .unwrap();
    assert_eq!(compacted.status, StatusCode::OK, "{}", compacted.text);
    assert!(
        compacted.text.contains(r#""content":"short""#),
        "{}",
        compacted.text
    );
    assert_eq!(provider_calls(&app.proxy), 2);
    assert_eq!(
        output_caps.lock().unwrap().as_slice(),
        [Some(16_u32), Some(32_u32)]
    );
    app.check_charge(&summary_tokens, 46).await;
    let refused = app.send(SUMMARY_CHAT, StatusCode::TOO_MANY_REQUESTS).await;
    assert_eq!(header_text(&refused, "rate_limit_type"), Some("tokens"));
    assert_eq!(provider_calls(&app.proxy), 2);
    app.shutdown().await;
}
