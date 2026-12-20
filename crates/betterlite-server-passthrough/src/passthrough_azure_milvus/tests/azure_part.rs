use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::assistant_keepalive::PingSetting;

use super::support::{
    FakeBody, FakeRegistry, FakeRouter, Fakes, MALFORMED_BODY_MESSAGE, assert_request_body_failure,
    authenticated, azure_store, error_message, internal_body_error, json, malformed_body, send,
};

fn routed(models: &[&str]) -> (Fakes, Arc<FakeRouter>) {
    let router = Arc::new(FakeRouter::new(models));
    let mut fakes = Fakes::new();
    fakes.router = Some(Arc::clone(&router));
    (fakes, router)
}

#[tokio::test]
async fn relays_the_first_router_model_part() {
    let (fakes, router) = routed(&["gpt-group"]);
    let response = send(
        &fakes,
        authenticated("POST", "/azure/v1/gpt-group/chat/completions"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let relays = router.relays();
    assert_eq!(relays.len(), 1);
    assert_eq!(relays[0].model, "gpt-group");
    assert_eq!(relays[0].endpoint, "v1/gpt-group/chat/completions");
    assert_eq!(relays[0].body, json(r#"{"collectionName":"coll"}"#));
    assert!(!relays[0].streaming);
    assert_eq!(relays[0].ping, None);
    assert!(fakes.handler.routes().is_empty());
}

#[tokio::test]
async fn a_streaming_router_part_carries_the_keepalive_interval() {
    let mut router = FakeRouter::new(&["gpt-group"]);
    router.streaming = true;
    let shared = Arc::new(router);
    let mut fakes = Fakes::new();
    fakes.router = Some(Arc::clone(&shared));
    fakes.ping = Some(PingSetting::Seconds(15.0));
    let response = send(&fakes, authenticated("POST", "/azure/gpt-group/chat")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let relays = shared.relays();
    assert!(relays[0].streaming);
    assert_eq!(relays[0].ping, Some(PingSetting::Seconds(15.0)));
}

#[tokio::test]
async fn a_single_part_skips_the_walk() {
    let (fakes, router) = routed(&["gpt-group"]);
    let response = send(&fakes, authenticated("POST", "/azure/gpt-group")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(router.calls().is_empty());
    assert_eq!(fakes.handler.routes()[0].provider.as_deref(), Some("azure"));
}

#[tokio::test]
async fn a_router_model_name_wins_over_an_index_with_that_name() {
    let (mut fakes, router) = routed(&["shared"]);
    fakes.registry = Arc::new(FakeRegistry::with_index("shared", azure_store()));
    let response = send(&fakes, authenticated("POST", "/azure/indexes/shared/query")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(router.relays()[0].model, "shared");
    assert!(fakes.handler.routes().is_empty());
}

#[tokio::test]
async fn a_managed_index_part_is_reached_with_a_router_present() {
    let (mut fakes, router) = routed(&["other"]);
    fakes.registry = Arc::new(FakeRegistry::with_index("idx1", azure_store()));
    let response = send(
        &fakes,
        authenticated("POST", "/azure_ai/indexes/idx1/query"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let forwarded = fakes.handler.routes();
    assert_eq!(forwarded[0].endpoint, "indexes/idx1/query");
    assert_eq!(forwarded[0].provider.as_deref(), Some("azure_ai"));
    assert!(router.relays().is_empty());
}

#[tokio::test]
async fn an_index_name_outside_the_indexes_segment_is_not_an_index() {
    let (mut fakes, router) = routed(&["other"]);
    fakes.registry = Arc::new(FakeRegistry::with_index("coll", azure_store()));
    let response = send(&fakes, authenticated("POST", "/azure/v1/coll/query")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(fakes.handler.routes()[0].provider.as_deref(), Some("azure"));
    assert!(router.relays().is_empty());
}

#[tokio::test]
async fn a_router_part_body_read_failure_is_internal() {
    let (mut fakes, _router) = routed(&["gpt-group"]);
    fakes.body = Arc::new(FakeBody::error(internal_body_error(
        "the body could not be read",
    )));
    let response = send(&fakes, authenticated("POST", "/azure/gpt-group/chat")).await;
    assert_eq!(
        error_message(response).await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "the body could not be read".to_owned()
        )
    );
}

#[tokio::test]
async fn a_router_part_malformed_body_is_a_request_body_error() {
    let (mut fakes, _router) = routed(&["gpt-group"]);
    fakes.body = Arc::new(FakeBody::error(malformed_body(MALFORMED_BODY_MESSAGE)));
    let response = send(&fakes, authenticated("POST", "/azure/gpt-group/chat")).await;
    assert_request_body_failure(response, MALFORMED_BODY_MESSAGE).await;
}
