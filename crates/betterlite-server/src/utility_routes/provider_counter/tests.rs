#![cfg(test)]

use std::time::Duration;

use betterlite_bedrock::aws_endpoints::live_reads::AWS_BEARER_TOKEN_BEDROCK;
use tokio::net::TcpListener;
use tokio::time::timeout;

use betterlite_models::model_registration::JsonObject;

use super::super::tests::router_selection::routed;
use super::super::tests::{config, message, request, serve_once};
use super::super::token_counter;
use super::count::ProviderCounter;
use super::provider_token_counter;
use crate::routes::tests::state_for;

const BEDROCK_COUNT_REPLY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 19\r\nConnection: close\r\n\r\n{\"inputTokens\": 12}";

// a bearer written into the shared live map after startup reaches the count, so the counter reads Shared.live_secrets per call
#[tokio::test]
async fn bedrock_counter_reads_the_shared_live_secrets() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let state = routed(&config(&format!(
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

#[test]
fn selected_provider_and_vertex_pins_override_the_startup_row() {
    let state = state_for(&config(
        "model_list:
  - model_name: voice
    litellm_params:
      model: gemini-2.5-flash
      custom_llm_provider: gemini
      vertex_project: old-project
      vertex_credentials: old-credentials
",
    ));
    let params: JsonObject = serde_json::from_str(
        r#"{
            "custom_llm_provider":"vertex_ai",
            "vertex_project":"new-project",
            "vertex_ai_project":"other-project",
            "vertex_location":"",
            "vertex_ai_location":"europe-west1",
            "vertex_ai_credentials":"selected-credentials"
        }"#,
    )
    .unwrap();
    let choice = provider_token_counter(&state, &state.config.model_list[0], &params);
    assert_eq!(choice.provider.as_deref(), Some("vertex_ai"));
    let Some(ProviderCounter::Vertex(vertex)) = choice.counter else {
        panic!("the selected provider should supply the Vertex counter");
    };
    let settings = &vertex.counter.settings;
    assert_eq!(settings.project.as_deref(), Some("new-project"));
    assert_eq!(settings.location.as_deref(), Some("europe-west1"));
    assert_eq!(
        settings.credentials.as_ref().unwrap().as_text(),
        Some("selected-credentials")
    );
}
