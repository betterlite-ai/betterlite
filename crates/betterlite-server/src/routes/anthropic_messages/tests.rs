#![cfg(test)]

mod auth;

use std::collections::BTreeMap;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use tower::ServiceExt as _;

use super::routes;
use super::unbuilt::UnbuiltDispatch;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesDispatch as _;
use crate::routes::tests::state_for;

const ROUTE_CONFIG: &str = "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: https://upstream.mock\n      api_key: sk-upstream\ngeneral_settings:\n  master_key: sk-route-test\n";

const REQUEST_BODY: &str = "{\"model\":\"messages-test\",\"max_tokens\":16,\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}]}";

#[tokio::test]
async fn unbuilt_dispatch_answers_the_not_built_failure() {
    let Err(error) = UnbuiltDispatch.dispatch(JsonMap::new()).await else {
        panic!("the unbuilt dispatch answered a success");
    };
    let MessagesCallError::Call(failure) = error else {
        panic!("the unbuilt dispatch answered another failure kind");
    };
    assert_eq!(failure.status, Some(500));
    assert_eq!(
        failure.message,
        DispatchError::NotBuilt {
            entry: "anthropic_messages"
        }
        .to_string()
    );
    assert_eq!(
        failure.message,
        "betterlite does not dispatch the anthropic_messages call yet"
    );
    assert!(failure.error_type.is_none());
    assert!(failure.timeout.is_none());
}

#[tokio::test]
async fn route_state_dispatches_through_the_unbuilt_dispatch() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(ROUTE_CONFIG)
    .unwrap();
    let state = state_for(&config);
    let router = routes(&state);
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header(header::CONTENT_TYPE, "application/json")
        .extension(master_caller())
        .body(Body::from(REQUEST_BODY))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "api_error");
    assert_eq!(
        body["error"]["message"],
        "betterlite does not dispatch the anthropic_messages call yet"
    );
}

#[tokio::test]
async fn an_unknown_model_never_reaches_the_unbuilt_dispatch() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(ROUTE_CONFIG)
    .unwrap();
    let state = state_for(&config);
    let router = routes(&state);
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header(header::CONTENT_TYPE, "application/json")
        .extension(master_caller())
        .body(Body::from(
            "{\"model\":\"unknown-model\",\"max_tokens\":16,\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}]}",
        ))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("Invalid model name passed in model=unknown-model"));
    assert!(!message.contains("does not dispatch"));
}

#[tokio::test]
async fn a_route_without_models_has_no_routing() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-route-test\n")
    .unwrap();
    let state = state_for(&config);
    let router = routes(&state);
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header(header::CONTENT_TYPE, "application/json")
        .extension(master_caller())
        .body(Body::from(REQUEST_BODY))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}
