use std::collections::BTreeMap;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use tower::ServiceExt as _;

use crate::routes::chat::chat_routes_with_call_id;
use crate::routes::tests::state_for;

const ANSWER: &str = r#"{"id":"chatcmpl-first","object":"chat.completion","created":1700000000,"model":"up","choices":[{"index":0,"message":{"role":"assistant","content":"first"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
const BODY: &str = r#"{"model":"g","messages":[{"role":"user","content":"hi"}]}"#;

// the bare test router has no Router to ask, so every request reaches the group's first startup row
#[tokio::test]
async fn bare_router_serves_the_first_startup_row() {
    let json = [("content-type", "application/json")];
    let answers = vec![reply("200 OK", &json, ANSWER); 3];
    let first = serve_each(answers.clone()).unwrap();
    let second = serve_each(answers).unwrap();
    let source = format!(
        "model_list:\n  - {{model_name: g, litellm_params: {{model: openai/up, api_key: sk-a, api_base: 'http://{}/v1'}}}}\n  - {{model_name: g, litellm_params: {{model: openai/up, api_key: sk-b, api_base: 'http://{}/v1'}}}}\n",
        first.address, second.address
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let state = state_for(&config);
    let app = chat_routes_with_call_id(state.chat_calls().unwrap(), false).unwrap();
    let statuses = [
        chat_status(&app).await,
        chat_status(&app).await,
        chat_status(&app).await,
    ];
    assert_eq!(statuses, [StatusCode::OK; 3]);
    assert_eq!(first.finish().unwrap().len(), 3);
    assert!(matches!(second.finish(), Err(FixtureError::NoRequest)));
}

async fn chat_status(app: &Router) -> StatusCode {
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(BODY))
        .unwrap();
    app.clone().oneshot(request).await.unwrap().status()
}
