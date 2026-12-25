#![cfg(test)]

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use axum::{Extension, Router};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{decisions_router, hidden_params};
use crate::app::inference::router_calls::router_calls;
use crate::auth_context::testing::master_caller;
use crate::routes::tests::{empty_config, state_for};

const NO_QUESTIONS: &str = r#"{"model":"decider"}"#;

fn application() -> Router {
    let state = state_for(&empty_config());
    let calls = router_calls(&state).unwrap();
    decisions_router(&state, &calls)
}

async fn post(application: Router, path: &str, body: &'static str) -> Response {
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    application.oneshot(request).await.unwrap()
}

async fn error_message(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    body["error"]["message"].as_str().unwrap().to_owned()
}

// the body check runs before the pre-call step, so a body with no questions is _invalid_request's 400 on every path, with no provider called
#[rstest]
#[case::systemone("/systemone")]
#[case::v1_systemone("/v1/systemone")]
#[case::decisions("/decisions")]
#[case::v1_decisions("/v1/decisions")]
#[tokio::test]
async fn decisions_router_answers_every_path(#[case] path: &str) {
    let application = application().layer(Extension(master_caller()));
    let response = post(application, path, NO_QUESTIONS).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let message = error_message(response).await;
    assert!(message.contains("Invalid Decisions request"), "{message}");
}

#[tokio::test]
async fn decisions_router_refuses_a_list_body() {
    let application = application().layer(Extension(master_caller()));
    let body = r#"[{"model":"decider","input":"hello"}]"#;
    let response = post(application, "/v1/decisions", body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let message = error_message(response).await;
    assert!(message.contains("Invalid Decisions request"), "{message}");
}

#[tokio::test]
async fn decisions_router_needs_a_caller() {
    let response = post(application(), "/v1/decisions", NO_QUESTIONS).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[test]
fn hidden_params_read_the_response_object() {
    let answered: Json =
        serde_json::from_str(r#"{"id":"d-1","_hidden_params":{"model_id":"m-1"}}"#).unwrap();
    let hidden = hidden_params(&answered).unwrap();
    assert_eq!(
        hidden.get("model_id").and_then(JsonValue::as_str),
        Some("m-1")
    );
    let bare: Json = serde_json::from_str(r#"{"id":"d-1"}"#).unwrap();
    assert!(hidden_params(&bare).unwrap().is_empty());
}
