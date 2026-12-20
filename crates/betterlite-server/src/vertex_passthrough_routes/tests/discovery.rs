use axum::http::StatusCode;

use super::support::{Fakes, body_text, call, detail_envelope, request, vector_store};

const URI: &str =
    "/vertex_ai/discovery/v1/projects/p/locations/us-central1/dataStores/vs-1/operations";

#[tokio::test]
async fn the_store_is_looked_up_and_the_callers_access_checked_before_the_rest() {
    let fakes = Fakes::new();
    fakes.store.found(vector_store(
        "vs-1",
        r#"{"vertex_project":"store-project","vertex_location":"europe-west4"}"#,
    ));
    let response = call(fakes.deps(), request("GET", URI)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let events = fakes.events.names();
    assert_eq!(events.len(), 7);
    assert_eq!(events[0], "store:vs-1");
    assert_eq!(events[1], "key:");
    assert_eq!(events[3], "access:vs-1");
    assert_eq!(
        events[4].strip_prefix("access-key:"),
        events[2].strip_prefix("key-accepted:")
    );
    assert_eq!(events[5], "credentials:store-project:europe-west4");
    assert!(events[6].starts_with("relay:"));
    assert_eq!(
        fakes.relay.seen()[0].target,
        "https://discoveryengine.googleapis.com/v1/projects/store-project/locations/europe-west4/dataStores/vs-1/operations"
    );
}

#[tokio::test]
async fn an_unknown_store_keeps_the_direct_pass_through() {
    let fakes = Fakes::new();
    let uri = "/vertex_ai/discovery/v1/projects/p/locations/us-central1/dataStores/vs-9/operations";
    let response = call(fakes.deps(), request("GET", uri)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let events = fakes.events.names();
    assert!(events.contains(&"store:vs-9".to_owned()));
    assert!(!events.iter().any(|event| event.starts_with("access:")));
    assert_eq!(
        fakes.relay.seen()[0].target,
        "https://discoveryengine.googleapis.com/v1/projects/p/locations/us-central1/dataStores/vs-9/operations"
    );
}

#[tokio::test]
async fn an_endpoint_without_a_data_store_never_consults_the_registry() {
    let fakes = Fakes::new();
    let uri = "/vertex_ai/discovery/v1/projects/p/locations/us-central1/publishers/google/models/m:generateContent";
    let response = call(fakes.deps(), request("GET", uri)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        !fakes
            .events
            .names()
            .iter()
            .any(|event| event.starts_with("store:"))
    );
}

#[tokio::test]
async fn a_store_id_keeps_dots_and_dashes_and_ends_at_a_slash() {
    let fakes = Fakes::new();
    let uri =
        "/vertex_ai/discovery/v1/projects/p/locations/us-central1/dataStores/my.app-1/operations";
    let response = call(fakes.deps(), request("GET", uri)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(fakes.events.names().contains(&"store:my.app-1".to_owned()));
}

#[tokio::test]
async fn an_empty_store_id_segment_is_skipped_for_the_next_match() {
    let fakes = Fakes::new();
    let uri = "/vertex_ai/discovery/v1/projects/p/locations/us-central1/dataStores//dataStores/real-id/operations";
    let response = call(fakes.deps(), request("GET", uri)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let events = fakes.events.names();
    assert!(events.contains(&"store:real-id".to_owned()));
    assert!(!events.contains(&"store:".to_owned()));
}

#[tokio::test]
async fn a_failed_lookup_is_the_500_validation_error() {
    let fakes = Fakes::new();
    fakes.store.lookup_fails();
    let response = call(fakes.deps(), request("GET", URI)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        detail_envelope(&body_text(response).await).detail,
        "Unable to validate vector store access"
    );
    assert!(fakes.relay.seen().is_empty());
}

#[tokio::test]
async fn a_denied_caller_is_the_403_access_error() {
    let fakes = Fakes::new();
    fakes.store.found(vector_store("vs-1", "{}"));
    fakes.store.denies();
    let response = call(fakes.deps(), request("GET", URI)).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        detail_envelope(&body_text(response).await).detail,
        "Access denied: You do not have permission to access this vector store"
    );
    assert!(fakes.relay.seen().is_empty());
}
