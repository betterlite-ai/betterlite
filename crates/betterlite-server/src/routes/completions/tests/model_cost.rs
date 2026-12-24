use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use tokio::net::TcpListener;
use tower::ServiceExt as _;

use super::{ANSWER, CHAT_ANSWER, config, serve};
use crate::routes::completions::routes;
use crate::routes::tests::{snapshot_over, state_for};

const DEPLOYMENTS: &str = "model_list:\n  - model_name: before-swap\n    litellm_params: {model: openai/swapped-chat-model, api_base: 'http://FIRST/v1', api_key: oracle-key}\n  - model_name: after-swap\n    litellm_params: {model: openai/swapped-chat-model, api_base: 'http://SECOND/v1', api_key: oracle-key}\n";

// what the provider behind the listener received for one text completion through the router built once
async fn sent_upstream(app: &Router, listener: TcpListener, model: &str, answer: &str) -> String {
    let request = Request::post("/v1/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer oracle-master")
        .body(Body::from(format!(
            r#"{{"model":"{model}","prompt":"hi"}}"#
        )))
        .expect("request");
    let (answered, sent) = tokio::join!(app.clone().oneshot(request), serve(listener, 200, answer));
    assert_eq!(
        answered.expect("response").status(),
        StatusCode::OK,
        "{sent}"
    );
    sent
}

#[tokio::test]
async fn completion_route_follows_a_swapped_cost_map() {
    let first = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let second = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let source = DEPLOYMENTS
        .replace("FIRST", &first.local_addr().expect("address").to_string())
        .replace("SECOND", &second.local_addr().expect("address").to_string());
    let state = state_for(&config(&source));
    let app = routes(&state);
    let before = sent_upstream(&app, first, "before-swap", ANSWER).await;
    assert!(before.contains(r#""prompt":"hi""#), "{before}");
    assert!(!before.contains(r#""role":"user""#), "{before}");
    let chat_map = r#"{"swapped-chat-model": {"litellm_provider": "openai", "mode": "chat"}}"#;
    state.executor.model_cost.store(snapshot_over(chat_map));
    let after = sent_upstream(&app, second, "after-swap", CHAT_ANSWER).await;
    assert!(after.contains(r#""role":"user""#), "{after}");
}
