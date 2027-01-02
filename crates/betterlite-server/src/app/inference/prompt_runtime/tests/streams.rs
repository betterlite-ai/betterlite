use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Extension;
use axum::http::StatusCode;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_key_lookup::{KeyAuthenticator, KeyLookupOutcome};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_rate_limit::limiter_records::{
    CacheCounterValue, RateLimitType, create_rate_limit_keys,
};
use rstest::rstest;

use super::key;
use super::order::at_capacity;
use crate::app::inference::chat_stream::tests::{DONE, FIRST, LAST, USAGE};
use crate::app::inference::router_completion::tests::install_router;
use crate::app::inference::tests::booted_proxy::{CHAT, hashed, open, read};
use crate::state::logging_wiring;

const LIMITS: &str = r#"{"tpm_limit":1000,"max_parallel_requests":1}"#;
const CHAT_BODY: &str = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Hi"}],"stream":true,"max_tokens":20}"#;
const RESPONSES_BODY: &str =
    r#"{"model":"limited-chat","input":"Hi","stream":true,"max_output_tokens":20}"#;
const COMPLETED: &str = r#"data: {"type":"response.completed","sequence_number":0,"response":{"id":"resp_end","object":"response","created_at":7,"model":"gpt-4o-mini","status":"completed","output":[],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}}

"#;

struct LimitedKey;

#[async_trait]
impl KeyAuthenticator for LimitedKey {
    async fn authenticate(&self, _presented: &str) -> Result<KeyLookupOutcome, KeyLookupError> {
        let auth = key(LIMITS);
        Ok(KeyLookupOutcome {
            hashed_token: hashed(&auth),
            auth,
        })
    }
}

fn chat_with_audio_usage() -> String {
    let usage = USAGE.replace(
        r#""usage":{"#,
        r#""usage":{"prompt_tokens_details":{"audio_tokens":1},"#,
    );
    assert_ne!(usage, USAGE);
    [FIRST, LAST, &usage, DONE].concat()
}

#[rstest]
#[case::chat_without_visible_usage(CHAT, CHAT_BODY, [FIRST, LAST, USAGE, DONE].concat(), "[DONE]")]
#[case::chat_audio_without_cache_count(CHAT, CHAT_BODY, chat_with_audio_usage(), "[DONE]")]
#[case::nested_response_usage("/v1/responses", RESPONSES_BODY, COMPLETED.to_owned(), "response.completed")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_list_charges_stream_once(
    #[case] path: &str,
    #[case] body: &str,
    #[case] events: String,
    #[case] terminal: &str,
) {
    let wire = reply("200 OK", &[("content-type", "text/event-stream")], &events);
    let provider = serve(wire, Duration::ZERO).unwrap();
    let upstream = format!("http://{}/v1", provider.address);
    let (router, state) = Box::pin(at_capacity(&upstream)).await;
    assert!(install_router(&state, false));
    let auth: Arc<dyn KeyAuthenticator> = Arc::new(LimitedKey);
    let response = open(router.layer(Extension(auth)), path, body).await;
    let answer = read(response).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert!(answer.text.contains(terminal), "{}", answer.text);
    if path == CHAT {
        assert!(!answer.text.contains("usage"), "{}", answer.text);
    }
    let sent = provider.finish().unwrap();
    assert_eq!(sent.line, format!("POST {path} HTTP/1.1"));
    let shared = &state.shared;
    shared.shutdown.start_shutdown();
    shared.http.drain(Duration::from_secs(10)).await.unwrap();
    let limiter = shared.proxy_logging.limiter.get().unwrap();
    assert!(limiter.stashes.is_empty());
    let tokens = create_rate_limit_keys("api_key", &hashed(&key(LIMITS)), RateLimitType::Tokens);
    let cache = &limiter.limiter.assembly.windows.cache;
    assert_eq!(
        cache.get_cache(&tokens, true).await,
        Some(CacheCounterValue::Int(5))
    );
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}
