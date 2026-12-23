use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use serde_json::json;

use super::EMBEDDING_ANSWER;
use crate::routes::chat::call_hooks::tests::{exchanged, hooked_app, posted};

#[tokio::test]
async fn embedding_answer_is_the_post_call_body_with_the_hook_headers() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        EMBEDDING_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let model = "openai/text-embedding-3-small";
    let (app, _state, test) = hooked_app(model, upstream.address, "").await;
    test.hooks
        .set_success(Ok(json!({"object": "list", "data": [], "model": "hooked"})));
    test.hooks.set_headers(BTreeMap::from([(
        String::from("x-hook"),
        String::from("checked"),
    )]));
    let request = posted("/v1/embeddings", r#"{"model":"routed","input":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(
        body,
        json!({"object": "list", "data": [], "model": "hooked"})
    );
    assert_eq!(exchange.headers["x-hook"], "checked");
    let calls = test.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::Aembedding)]
    );
    assert_eq!(calls.successes, 1);
    assert_eq!(calls.headers, 1);
    assert!(exchange.sent.contains(r#""hi""#), "{}", exchange.sent);
}
