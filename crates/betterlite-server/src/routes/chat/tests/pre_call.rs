use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;

use rstest::rstest;

use super::ANSWER;
use crate::routes::chat::call_hooks::tests::{
    assert_generated_id, drain_tasks, exchanged, hooked_app, json, posted,
};
use crate::routes::chat::stepped::intake_view;

#[tokio::test]
async fn a_model_that_is_no_string_is_refused_before_the_provider() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let request = posted("/v1/chat/completions", r#"{"model":5,"messages":[]}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(
        exchange.status,
        StatusCode::BAD_REQUEST,
        "{}",
        exchange.body
    );
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body["error"]["message"], "'model' must be a string.");
    assert_eq!(body["error"]["param"], "model");
    assert_eq!(body["error"]["code"], "400");
    assert_generated_id(&exchange.headers);
    assert!(body["error"].get("litellm_call_id").is_none());
    assert!(exchange.sent.is_empty(), "{}", exchange.sent);
    assert!(test.hooks.calls().during.is_empty());
}

#[rstest]
#[case::body("/v1/chat/completions", "asked")]
#[case::query_version("/v1/chat/completions?api-version=2024-10-21", "asked")]
#[case::engine("/engines/asked/chat/completions", "body-model")]
#[case::deployment("/openai/deployments/asked/chat/completions", "body-model")]
#[tokio::test]
async fn the_alias_map_routes_and_the_answer_keeps_the_client_model(
    #[case] path: &str,
    #[case] model: &str,
) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let extra = "litellm_settings:\n  model_alias_map:\n    asked: routed\n";
    let (app, _state, _test) = hooked_app("openai/gpt-4o-mini", upstream.address, extra).await;
    let body = format!(r#"{{"model":"{model}","messages":[{{"role":"user","content":"hi"}}]}}"#);
    let exchange = exchanged(app, posted(path, &body), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let answered: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(answered["model"], model);
    assert!(
        exchange.sent.contains(r#""model":"gpt-4o-mini""#),
        "{}",
        exchange.sent
    );
}

#[tokio::test]
async fn the_step_call_id_names_the_answer() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let body = r#"{"model":"routed","messages":[{"role":"user","content":"hi"}]}"#;
    let exchange = exchanged(app, posted("/v1/chat/completions", body), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert_eq!(exchange.headers["x-litellm-call-id"], "client-call");
    drain_tasks(&state).await;
    let statuses = test.statuses.statuses();
    assert_eq!(statuses.len(), 1);
    assert!(
        statuses.iter().all(|(id, _status)| id == "client-call"),
        "{statuses:?}"
    );
}

#[test]
fn the_intake_view_reads_the_edge_overrides_from_the_step_data() {
    let data = serde_json::from_value(json!({
        "model": "routed",
        "organization": "org-step",
        "timeout": 8.5
    }))
    .unwrap();
    let view = intake_view(&data).unwrap();
    assert_eq!(view.backend.organization.as_deref(), Some("org-step"));
    assert_eq!(view.backend.timeout, Some(8.5_f64));
    assert!(view.data.contains_key("model"));
}

#[tokio::test]
async fn a_body_that_is_no_object_keeps_the_route_parse_error() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from("[1]"))
        .unwrap();
    let exchange = exchanged(app, request, upstream).await;
    assert!(exchange.status.is_client_error(), "{}", exchange.body);
    assert!(exchange.sent.is_empty(), "{}", exchange.sent);
    assert!(test.hooks.calls().during.is_empty());
}
