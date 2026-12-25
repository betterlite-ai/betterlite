use std::sync::Arc;
use std::time::Instant;

use axum::http::Request;
use betterlite_core::routes::CallType;
use betterlite_openai::chat::ChatRequest;
use betterlite_redact::secret::Redactor;
use tokio::sync::OnceCell;

use crate::app::inference::success_logging::SuccessExit;
use crate::routes::chat::streaming::ChatCalls;
use crate::routes::chat::{
    CallContext, ChatRouteState, ErrorLayer, PreparedChat, Stepped, execute_chat,
};
use crate::routes::tests::state_for;
use crate::routes::tests::xai_failure::{assert_posted, hooked, rejecting, step_state, xai_config};

// the pre-call step's state rides the dispatch to the xAI call, whose except block posts on it before the error answer
#[tokio::test]
async fn chat_failure_posts_on_the_pre_call_state() {
    let upstream = rejecting();
    let config = xai_config(&format!("http://{}/v1", upstream.address));
    let server = state_for(&config);
    let calls = ChatCalls::new(&config, Arc::clone(&server.executor), &server).unwrap();
    let errors = Arc::new(ErrorLayer::new(Redactor::clone(&server.redactor)).unwrap());
    let route = ChatRouteState {
        executor: Arc::clone(&server.executor),
        calls: Arc::new(calls),
        include_call_id: false,
        errors: Arc::clone(&errors),
        step: Arc::new(OnceCell::new()),
        cache: Arc::new(OnceCell::new()),
    };
    let logging = step_state();
    let (parts, ()) = Request::new(()).into_parts();
    let body = br#"{"model":"g","messages":[{"role":"user","content":"hi"}]}"#;
    let prepared = PreparedChat {
        request: ChatRequest::parse(body).unwrap(),
        has_content: true,
        stream: None,
        stepped: Some(Stepped {
            hooked: hooked(&server, CallType::Acompletion, &logging),
            exit: SuccessExit::for_server(&server).unwrap(),
            server: Arc::clone(&server),
            parts,
            client_model: None,
            cache: None,
        }),
    };
    let call = CallContext {
        id: "call_fixed",
        include_in_body: false,
        started: Instant::now(),
        errors: &errors,
    };
    let deployment = server.executor.deployments[0].clone();
    let response = execute_chat(&route, prepared, &deployment, &call).await;
    assert_eq!(response.status().as_u16(), 400_u16);
    let sent = upstream.finish().unwrap();
    assert!(sent.line.contains("/v1/chat/completions"), "{}", sent.line);
    assert_posted(&logging);
}
