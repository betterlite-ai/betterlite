#![cfg(test)]

use std::time::Duration;

use betterlite_bedrock::aws_endpoints::live_reads::AWS_BEARER_TOKEN_BEDROCK;
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::super::tests::{config, message, request, serve_once};
use super::super::token_counter;
use crate::routes::tests::state_for;

const BEDROCK_COUNT_REPLY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 19\r\nConnection: close\r\n\r\n{\"inputTokens\": 12}";

// a bearer written into the shared live map after startup reaches the count, so the counter reads Shared.live_secrets per call
#[tokio::test]
async fn bedrock_counter_reads_the_shared_live_secrets() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let state = state_for(&config(&format!(
        "model_list:\n  - model_name: count-model\n    litellm_params:\n      model: bedrock/anthropic.claude-3-5-sonnet-20240620-v1:0\n      api_base: http://{address}\n      aws_region_name: us-east-1\n"
    )));
    state.shared.live_secrets.environment.lock().await.insert(
        AWS_BEARER_TOKEN_BEDROCK.to_owned(),
        "live-count-bearer".to_owned(),
    );
    let mut held = request("count-model");
    held.messages = Some(vec![message("user", "hello")]);
    let (result, served) = tokio::join!(
        token_counter(&state, &held, true),
        timeout(
            Duration::from_secs(5),
            serve_once(listener, BEDROCK_COUNT_REPLY)
        )
    );
    let request_head = served
        .expect("the count request arrives within the timeout")
        .to_lowercase();
    assert!(
        request_head.contains("authorization: bearer live-count-bearer"),
        "{request_head}"
    );
    let answer = result.expect("the provider count answers");
    assert_eq!(answer.total_tokens, 12);
}
