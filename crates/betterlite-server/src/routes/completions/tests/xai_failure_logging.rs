use std::time::Instant;

use crate::app::inference::evals::tests::capture;
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_openai::text_completion_request::CompletionRequest;
use indexmap::IndexMap;

use crate::api::anthropic_messages_routes::tests::support::CALL_ID;
use crate::routes::chat::call_hooks::RouteCall;
use crate::routes::completions::{completion_state, execute};
use crate::routes::tests::state_for;
use crate::routes::tests::xai_failure::{REJECTION, hooked, rejecting, step_state, xai_config};

// atext_completion bridges the xAI deployment to its chat call, which posts the failure on the step's state
#[tokio::test]
async fn text_completion_failure_posts_on_the_pre_call_state() {
    let details = failed_call(br#"{"model":"g","prompt":"hi"}"#).await;
    let input = serde_json::from_str::<Json>(r#"[{"role":"user","content":"hi"}]"#).unwrap();
    assert_eq!(details.get("input"), Some(&input));
    assert_eq!(
        details.get("original_response"),
        Some(&Json::Text(REJECTION.to_owned()))
    );
    // The completion route logs the failure after xAI posts the provider response.
    assert_eq!(
        details.get("log_event_type"),
        Some(&Json::Text("failed_api_call".to_owned()))
    );
}

#[tokio::test]
async fn private_failure_headers() {
    let details = failed_call(br#"{"model":"g","prompt":"hi","extra_headers":{"x-trace":"trace-marker","CoOkIe":"cookie-secret","X-McP-AuTh":"mcp-secret"}}"#).await;
    let Some(Json::Object(args)) = details.get("additional_args") else {
        panic!("no failure arguments recorded")
    };
    let Some(Json::Object(headers)) = args.get("headers") else {
        panic!("no trace header recorded")
    };
    assert_eq!(headers.len(), 1);
    assert_eq!(
        headers.get("x-trace"),
        Some(&Json::Text("trace-marker".to_owned()))
    );
    let logged = serde_json::to_string(&details)
        .unwrap()
        .to_ascii_lowercase();
    assert!(!logged.contains("cookie"));
    assert!(!logged.contains("x-mcp-auth"));
    assert!(!logged.contains("mcp-secret"));
}

async fn failed_call(body: &[u8]) -> IndexMap<String, Json> {
    let upstream = rejecting();
    let config = xai_config(&format!("http://{}/v1", upstream.address));
    let server = state_for(&config);
    let route = completion_state(&server);
    let logging = step_state();
    let call = RouteCall {
        id: CALL_ID,
        started: Instant::now(),
        include_call_id: false,
        stepped: Some(hooked(&server, CallType::AtextCompletion, &logging)),
        exit: None,
    };
    let request = CompletionRequest::parse(body).unwrap();
    let deployment = server.executor.deployments[0].clone();
    let response = Box::pin(execute(&route, request, &deployment, call, None)).await;
    assert_eq!(response.status().as_u16(), 400_u16);
    let sent = capture(upstream).await.unwrap();
    assert!(sent.line.contains("/v1/chat/completions"), "{}", sent.line);
    let state = logging.lock().unwrap();
    assert_eq!(state.litellm_call_id, CALL_ID);
    state.model_call_details.clone()
}
