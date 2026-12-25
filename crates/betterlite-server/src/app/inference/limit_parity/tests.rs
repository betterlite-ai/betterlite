#![cfg(test)]

mod providers;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::proxy_hook_selection::LEGACY_RATE_LIMITING_VARIABLE;
use betterlite_rate_limit::limiter_records::{RateLimitType, create_rate_limit_keys};
use chrono::{NaiveDateTime, TimeDelta, Utc};
use futures_util::StreamExt as _;
use indexmap::IndexMap;
use rstest::rstest;
use tokio::time::{sleep, timeout};

use self::providers::{Hold, held_provider, stream_provider, streamed_provider};
use crate::app::inference::tests::booted_proxy::{
    ANSWER, Answer, CONFIG, HELLO, POLL, POLLS, Proxy, Stored, answering, boot, chat, count,
    hashed, header_text, key, open, provider_calls, read, settles_to, stop,
};
use crate::proxy_logging::adapters::limiter::legacy::slot::InstalledLimiter;
use crate::proxy_logging::adapters::limiter::tests::support::{event, payload, with_usage};

const WAIT: Duration = Duration::from_secs(10);
const SINGLE_SLOT: &str = r#"{"max_parallel_requests":1}"#;
const REMAINING_TOKENS: &str = "x-ratelimit-api_key-remaining-tokens";
const UNRESERVED: &[(&str, &str)] = &[("LITELLM_TPM_TOKEN_RESERVATION_ENABLED", "false")];
const STREAM: &str = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Say hello."}],"stream":true,"stream_options":{"include_usage":true}}"#;
const CHILD_RESPONSE: &str =
    r#"{"usage":{"prompt_tokens":5,"completion_tokens":15,"total_tokens":20}}"#;
const RESET_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

// which handler startup put in the one parallel_request_limiter slot
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Selected {
    V3,
    Legacy,
}

// the v3 counter the reservation and the success charge both move
fn tokens_key(auth: &UserAPIKeyAuth) -> String {
    create_rate_limit_keys("api_key", &hashed(auth), RateLimitType::Tokens)
}

fn remaining_tokens(answer: &Answer) -> i64 {
    header_text(answer, REMAINING_TOKENS)
        .unwrap()
        .parse()
        .unwrap()
}

// a disconnect release runs after the drop, so the call is repeated until it is let in or the polls run out
async fn admitted(proxy: &Proxy) -> Answer {
    for _poll in 0..POLLS {
        let answer = chat(proxy, HELLO).await;
        if answer.status != StatusCode::TOO_MANY_REQUESTS {
            return answer;
        }
        sleep(POLL).await;
    }
    chat(proxy, HELLO).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_request_releases_slot() {
    let hold = Hold::default();
    let proxy = Box::pin(boot(CONFIG, &[], key(SINGLE_SLOT), held_provider(&hold))).await;
    let first = tokio::spawn(open(proxy.router.clone(), HELLO));
    timeout(WAIT, hold.arrived.notified()).await.unwrap();
    // the held call still owns the key's one slot
    let refused = chat(&proxy, HELLO).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text
    );
    assert_eq!(
        header_text(&refused, "rate_limit_type"),
        Some("max_parallel_requests")
    );
    hold.release.notify_one();
    let held = read(timeout(WAIT, first).await.unwrap().unwrap()).await;
    assert_eq!(held.status, StatusCode::OK, "{}", held.text);
    let third = chat(&proxy, HELLO).await;
    assert_eq!(third.status, StatusCode::OK, "{}", third.text);
    assert_eq!(provider_calls(&proxy), 2_usize);
    stop(&proxy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_stream_releases() {
    let proxy = Box::pin(boot(CONFIG, &[], key(SINGLE_SLOT), stream_provider())).await;
    let streaming = open(proxy.router.clone(), STREAM).await;
    assert_eq!(streaming.status(), StatusCode::OK);
    let mut frames = streaming.into_body().into_data_stream();
    let started = timeout(WAIT, frames.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!started.is_empty());
    let refused = chat(&proxy, HELLO).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text
    );
    // the client goes away mid-stream, and the disconnect gives the slot back
    drop(frames);
    let third = admitted(&proxy).await;
    assert_eq!(third.status, StatusCode::OK, "{}", third.text);
    assert_eq!(provider_calls(&proxy), 2_usize);
    stop(&proxy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_settles_before_next_call() {
    let reserved_key = key(r#"{"tpm_limit":60}"#);
    let reserved_tokens = tokens_key(&reserved_key);
    let reserved = Box::pin(boot(CONFIG, &[], reserved_key, answering(ANSWER))).await;
    let first = chat(&reserved, HELLO).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    // the success charge swaps the reservation for the 7 tokens the answer used
    settles_to(&reserved, &reserved_tokens, Stored::Count(7_i64)).await;
    let next = chat(&reserved, HELLO).await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.text);
    // both calls reserve the same amount, so the headers differ by the first call's actual use
    let spent = remaining_tokens(&first).checked_sub(remaining_tokens(&next));
    assert_eq!(spent, Some(7_i64));
    stop(&reserved).await;
    let unreserved_key = key(r#"{"tpm_limit":5}"#);
    let unreserved_tokens = tokens_key(&unreserved_key);
    let unreserved = Box::pin(boot(CONFIG, UNRESERVED, unreserved_key, answering(ANSWER))).await;
    let admitted_first = chat(&unreserved, HELLO).await;
    assert_eq!(
        admitted_first.status,
        StatusCode::OK,
        "{}",
        admitted_first.text
    );
    settles_to(&unreserved, &unreserved_tokens, Stored::Count(7_i64)).await;
    // nothing was held at admission, so only the settled 7 tokens fill the limit of 5
    let refused = chat(&unreserved, HELLO).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text
    );
    assert_eq!(header_text(&refused, "rate_limit_type"), Some("tokens"));
    assert_eq!(provider_calls(&unreserved), 1_usize);
    stop(&unreserved).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_usage_is_settled() {
    let auth = key(r#"{"tpm_limit":16}"#);
    let tokens = tokens_key(&auth);
    let proxy = Box::pin(boot(CONFIG, &[], auth, streamed_provider())).await;
    let streamed = chat(&proxy, STREAM).await;
    assert_eq!(streamed.status, StatusCode::OK, "{}", streamed.text);
    assert!(
        streamed.text.contains(r#""total_tokens":12"#),
        "{}",
        streamed.text
    );
    settles_to(&proxy, &tokens, Stored::Count(12_i64)).await;
    // the settled 12 and the next call's reservation pass 16, which the reservation alone never would
    let refused = chat(&proxy, HELLO).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text
    );
    assert_eq!(header_text(&refused, "rate_limit_type"), Some("tokens"));
    stop(&proxy).await;
    // with the logging work drained, a second charge for the same stream would show here
    assert_eq!(count(&proxy, &tokens).await, Some(12_i64));
    assert_eq!(provider_calls(&proxy), 1_usize);
}

// hooks/__init__.py picks legacy only when the lowercased value is "true"; v3 answers its window and the UTC end of it
#[rstest]
#[case::absent(&[], Selected::V3)]
#[case::one(&[(LEGACY_RATE_LIMITING_VARIABLE, "1")], Selected::V3)]
#[case::upper_true(&[(LEGACY_RATE_LIMITING_VARIABLE, "TRUE")], Selected::Legacy)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selection_and_header_contracts(
    #[case] environment: &[(&str, &str)],
    #[case] expected: Selected,
) {
    let auth = key(r#"{"max_parallel_requests":0}"#);
    let proxy = Box::pin(boot(CONFIG, environment, auth, answering(ANSWER))).await;
    let installed = proxy.state.shared.proxy_logging.limiter.inner.get();
    let selected = installed.map(|limiter| match limiter {
        InstalledLimiter::V3(_) => Selected::V3,
        InstalledLimiter::Legacy(_) => Selected::Legacy,
    });
    assert_eq!(selected, Some(expected));
    let refused = chat(&proxy, HELLO).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text
    );
    let retry: f64 = header_text(&refused, "retry-after")
        .unwrap()
        .parse()
        .unwrap();
    assert!(retry > 0.0_f64, "{retry}");
    assert!(retry <= 60.0_f64, "{retry}");
    let reset = header_text(&refused, "reset_at");
    match expected {
        Selected::V3 => {
            assert_eq!(header_text(&refused, "retry-after"), Some("60"));
            let moment = reset.unwrap().strip_suffix(" UTC").unwrap();
            let end = NaiveDateTime::parse_from_str(moment, RESET_FORMAT).unwrap();
            let ahead = end.and_utc().signed_duration_since(Utc::now());
            assert!(ahead > TimeDelta::zero(), "{moment}");
            assert!(ahead <= TimeDelta::seconds(60_i64), "{moment}");
        }
        Selected::Legacy => assert!(reset.is_none()),
    }
    assert_eq!(provider_calls(&proxy), 0_usize);
    stop(&proxy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_keeps_parent_stash() {
    let hold = Hold::default();
    let auth = key(r#"{"max_parallel_requests":1,"tpm_limit":1000}"#);
    let hash = hashed(&auth);
    let tokens = tokens_key(&auth);
    let proxy = Box::pin(boot(CONFIG, &[], auth, held_provider(&hold))).await;
    let parent = tokio::spawn(open(proxy.router.clone(), HELLO));
    timeout(WAIT, hold.arrived.notified()).await.unwrap();
    let reserved = count(&proxy, &tokens).await.unwrap();
    let Some(InstalledLimiter::V3(set)) = proxy.state.shared.proxy_logging.limiter.inner.get()
    else {
        panic!("startup installs the v3 limiter");
    };
    // a success callback under the parent's key with its own call id, as the compaction summary's completion sends
    let mut child = with_usage(payload(Some("child-call")), Some(CHILD_RESPONSE), None);
    child.metadata.user_api_key_hash = Some(hash);
    let logged = Arc::new(event(child, IndexMap::new()));
    set.callbacks
        .success
        .async_log_success_event(logged)
        .await
        .unwrap();
    assert_eq!(count(&proxy, &tokens).await, reserved.checked_add(20_i64));
    // the child charge released nothing, so the parent still holds the key's one slot
    let refused = chat(&proxy, HELLO).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text
    );
    hold.release.notify_one();
    let answered = read(timeout(WAIT, parent).await.unwrap().unwrap()).await;
    assert_eq!(answered.status, StatusCode::OK, "{}", answered.text);
    // the parent's own settlement swaps its untouched reservation for its 7 tokens beside the child's 20
    settles_to(&proxy, &tokens, Stored::Count(27_i64)).await;
    assert_eq!(provider_calls(&proxy), 1_usize);
    stop(&proxy).await;
}
