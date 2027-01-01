use std::sync::Arc;
use std::time::Instant;

use axum::http::Request;
use betterlite_core::routes::CallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;

use crate::api::anthropic_messages_routes::tests::support::CALL_ID;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::success_logging::SuccessExit;
use crate::routes::chat::prompt_execution::chat_state;
use crate::routes::chat::{CallContext, PreparedChat, Stepped, execute_chat};
use crate::routes::tests::state_for;
use crate::routes::tests::xai_failure::{REJECTION, hooked, rejecting, step_state, xai_config};

fn assert_failure_log(state: &LoggingState) {
    assert_eq!(state.litellm_call_id, CALL_ID);
    let details = &state.model_call_details;
    let input = serde_json::from_str::<Json>(r#"[{"role":"user","content":"hi"}]"#).unwrap();
    assert_eq!(details.get("input"), Some(&input));
    assert_eq!(
        details.get("original_response"),
        Some(&Json::Text(REJECTION.to_owned()))
    );
    let args = serde_json::from_str::<Json>(r#"{"headers":{"x-id":"supplied"}}"#).unwrap();
    assert_eq!(details.get("additional_args"), Some(&args));
    // The wrapper's failure handler changes the event after xAI posts the original error.
    assert_eq!(
        details.get("log_event_type"),
        Some(&Json::Text("failed_api_call".to_owned()))
    );
}

// the pre-call step's state rides the dispatch to the xAI call, whose except block posts on it before the error answer
#[tokio::test]
async fn chat_failure_posts_on_the_pre_call_state() {
    let upstream = rejecting();
    let config = xai_config(&format!("http://{}/v1", upstream.address));
    let server = state_for(&config);
    let route = chat_state(&server).unwrap();
    let logging = step_state();
    let (parts, ()) = Request::new(()).into_parts();
    let body = br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"headers":{"x-id":"supplied"}}"#;
    let prepared = PreparedChat {
        request: ChatRequest::parse(body).unwrap(),
        has_content: true,
        stream: None,
        stepped: Some(Stepped {
            hooked: hooked(&server, CallType::Acompletion, &logging),
            exit: SuccessExit::for_server(&server).unwrap(),
            failure: Arc::new(FailureExit::for_server(&server).unwrap()),
            server: Arc::clone(&server),
            parts,
            client_model: None,
            cache: None,
            routed: None,
        }),
    };
    let call = CallContext {
        id: CALL_ID,
        include_in_body: false,
        started: Instant::now(),
        errors: &route.errors,
    };
    let deployment = server.executor.deployments[0].clone();
    let response = Box::pin(execute_chat(&route, prepared, &deployment, &call)).await;
    assert_eq!(response.status().as_u16(), 400_u16);
    let sent = upstream.finish().unwrap();
    assert!(sent.line.contains("/v1/chat/completions"), "{}", sent.line);
    assert_failure_log(&logging.lock().unwrap());
}
