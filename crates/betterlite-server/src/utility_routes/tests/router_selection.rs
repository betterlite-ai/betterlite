use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;

use super::{counted, message, request, token_counter};
use crate::app::inference::router_calls::realtime_executors::tests::{add_live, configured};

#[tokio::test]
async fn router_counts_live_deployment_with_its_own_key() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"input_tokens":37}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let state = configured("127.0.0.1:1".parse().unwrap());
    add_live(&state, upstream.address, "openai/gpt-4o");
    let mut held = request("fresh");
    held.messages = Some(vec![message("user", "hello")]);
    let local = counted(&state, &held).await;
    assert_eq!(local.model_used, "gpt-4o");
    let result = token_counter(&state, &held, true).await.unwrap();
    assert_eq!(result.total_tokens, 37);
    assert_eq!(result.request_model, "fresh");
    assert_eq!(result.model_used, "gpt-4o");
    assert_eq!(result.tokenizer_type, "openai_api");
    assert!(upstream.finish().unwrap().head.contains("Bearer live-key"));
}

#[tokio::test]
async fn router_missing_deployment_counts_the_request_model() {
    let state = configured("127.0.0.1:1".parse().unwrap());
    let mut held = request("gpt-4");
    held.prompt = Some(String::from("hello world"));
    let result = token_counter(&state, &held, true).await.unwrap();
    assert_eq!(result.request_model, "gpt-4");
    assert_eq!(result.model_used, "gpt-4");
    assert_eq!(result.tokenizer_type, "openai_tokenizer");
    assert!(result.total_tokens > 0);
}
