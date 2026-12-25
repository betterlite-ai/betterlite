#![cfg(test)]

use std::convert::Infallible;
use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_stream::stream;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::proxy_hook_selection::LEGACY_RATE_LIMITING_VARIABLE;
use betterlite_rate_limit::limiter_records::{RateLimitType, create_rate_limit_keys};
use chrono::{NaiveDateTime, TimeDelta, Utc};
use futures_util::StreamExt as _;
use rstest::rstest;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use crate::app::inference::tests::booted_proxy::{
    ANSWER, Answer, CONFIG, HELLO, POLL, POLLS, Proxy, Stored, answering, boot, chat, count,
    hashed, header_text, key, open, provider_calls, read, settles_to, stop,
};
use crate::proxy_logging::adapters::limiter::legacy::slot::InstalledLimiter;

const CHAT: &str = "/v1/chat/completions";
const WAIT: Duration = Duration::from_secs(10);
const SINGLE_SLOT: &str = r#"{"max_parallel_requests":1}"#;
const REMAINING_TOKENS: &str = "x-ratelimit-api_key-remaining-tokens";
const UNRESERVED: &[(&str, &str)] = &[("LITELLM_TPM_TOKEN_RESERVATION_ENABLED", "false")];
const STREAM: &str = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Say hello."}],"stream":true,"stream_options":{"include_usage":true}}"#;
const FIRST_CHUNK: &str = "data: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n";
const STREAMED: &str = "data: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello.\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"id\":\"chatcmpl-limit-parity\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":3,\"total_tokens\":12}}\n\ndata: [DONE]\n\n";
const RESET_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

// which handler startup put in the one parallel_request_limiter slot
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Selected {
    V3,
    Legacy,
}

// the provider's first call, held until the test lets it go; later calls answer at once
#[derive(Clone, Default)]
struct Hold {
    arrived: Arc<Notify>,
    release: Arc<Notify>,
    taken: Arc<AtomicBool>,
}

async fn held_answer(State(hold): State<Hold>) -> impl IntoResponse {
    if !hold.taken.swap(true, Ordering::SeqCst) {
        hold.arrived.notify_one();
        hold.release.notified().await;
    }
    ([(CONTENT_TYPE, "application/json")], ANSWER)
}

// a first call streams one chunk and never ends, as a provider still generating does; later calls answer at once
fn streaming_or_answer(first: bool) -> Response {
    if !first {
        return ([(CONTENT_TYPE, "application/json")], ANSWER).into_response();
    }
    let body = stream! {
        yield Ok::<_, Infallible>(FIRST_CHUNK);
        pending::<()>().await;
    };
    (
        [(CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(body),
    )
        .into_response()
}

fn stream_provider() -> Router {
    let taken = Arc::new(AtomicBool::new(false));
    Router::new().route(
        CHAT,
        post(move || {
            let first = !taken.swap(true, Ordering::SeqCst);
            async move { streaming_or_answer(first) }
        }),
    )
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
    let provider = Router::new()
        .route(CHAT, post(held_answer))
        .with_state(hold.clone());
    let proxy = Box::pin(boot(CONFIG, &[], key(SINGLE_SLOT), provider)).await;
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
    let provider = Router::new().route(
        CHAT,
        post(|| async { ([(CONTENT_TYPE, "text/event-stream")], STREAMED) }),
    );
    let proxy = Box::pin(boot(CONFIG, &[], auth, provider)).await;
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
        Selected::Legacy => assert_eq!(reset, None),
    }
    assert_eq!(provider_calls(&proxy), 0_usize);
    stop(&proxy).await;
}
