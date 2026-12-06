use std::sync::Arc;

use axum::body::Body;
use axum::response::Response;
use betterlite_models::identity::provider_id::ProviderId;
use secrecy::SecretString;

use super::support::authenticated;
use crate::passthrough_openai_routes::testing::{RecordingRouteHandler, user_key};
use crate::passthrough_openai_routes::{OpenAiPassThroughArgs, openai_pass_through};

#[tokio::test]
async fn openai_handler_streams_when_the_url_has_stream() {
    let handler = Arc::new(RecordingRouteHandler::new());
    let handler_port: Arc<dyn crate::passthrough_openai_routes::ports::PassThroughRoutePort> =
        Arc::clone(&handler);
    let key = user_key().expect("the test key builds");
    let api_key = SecretString::from("sk-test".to_owned());
    let response = openai_pass_through(OpenAiPassThroughArgs {
        endpoint: "v1/stream-test?x=1",
        request: authenticated("POST", "/openai/v1/stream-test?x=1"),
        response: Response::new(Body::empty()),
        key: &key,
        handler: handler_port,
        base_target_url: "https://api.openai.com/",
        api_key: Some(&api_key),
        provider: ProviderId::Openai,
        extra_headers: None,
    })
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::CREATED);
    let routes = handler.routes();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].endpoint, "v1/stream-test?x=1");
    assert_eq!(routes[0].target, "https://api.openai.com/v1/stream-test");
    assert!(routes[0].streaming);
    assert_eq!(routes[0].provider.as_deref(), Some("openai"));
    assert_eq!(routes[0].authorization.as_deref(), Some("Bearer sk-test"));
}

#[tokio::test]
async fn openai_handler_without_stream_in_the_url_is_not_streaming() {
    let handler = Arc::new(RecordingRouteHandler::new());
    let handler_port: Arc<dyn crate::passthrough_openai_routes::ports::PassThroughRoutePort> =
        Arc::clone(&handler);
    let key = user_key().expect("the test key builds");
    let response = openai_pass_through(OpenAiPassThroughArgs {
        endpoint: "models",
        request: authenticated("POST", "/openai/models"),
        response: Response::new(Body::empty()),
        key: &key,
        handler: handler_port,
        base_target_url: "https://api.openai.com/",
        api_key: None,
        provider: ProviderId::Azure,
        extra_headers: None,
    })
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::CREATED);
    let routes = handler.routes();
    assert_eq!(routes[0].target, "https://api.openai.com/models");
    assert!(!routes[0].streaming);
    assert_eq!(routes[0].provider.as_deref(), Some("azure"));
    assert_eq!(routes[0].authorization, None);
}

#[tokio::test]
async fn openai_handler_rejects_an_invalid_base_url() {
    let handler = Arc::new(RecordingRouteHandler::new());
    let handler_port: Arc<dyn crate::passthrough_openai_routes::ports::PassThroughRoutePort> =
        Arc::clone(&handler);
    let key = user_key().expect("the test key builds");
    let response = openai_pass_through(OpenAiPassThroughArgs {
        endpoint: "models",
        request: authenticated("POST", "/openai/models"),
        response: Response::new(Body::empty()),
        key: &key,
        handler: handler_port,
        base_target_url: "not a url",
        api_key: None,
        provider: ProviderId::Openai,
        extra_headers: None,
    })
    .await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(handler.routes().is_empty());
}
