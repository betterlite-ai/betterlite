use axum::http::StatusCode;

use super::support::{Fakes, call, call_authed, request, vector_store};

const DISCOVERY: &str =
    "/vertex_ai/discovery/v1/projects/p/locations/us-central1/dataStores/vs-1/operations";
const AI: &str =
    "/vertex_ai/v1/projects/p/locations/us-central1/publishers/google/models/m:generateContent";
const ALIAS: &str =
    "/vertex-ai/v1/projects/p/locations/us-central1/publishers/google/models/m:generateContent";

#[tokio::test]
async fn every_registered_path_serves_the_five_methods() {
    for path in [DISCOVERY, AI, ALIAS] {
        for method in ["GET", "POST", "PUT", "DELETE", "PATCH"] {
            let fakes = Fakes::new();
            let response = call_authed(&fakes, request(method, path)).await;
            assert_eq!(response.status(), StatusCode::OK, "{method} {path}");
            assert_eq!(fakes.relay.seen().len(), 1, "{method} {path}");
        }
    }
}

#[tokio::test]
async fn each_path_hands_its_tail_to_the_relay() {
    for (path, tail) in [
        (
            DISCOVERY,
            "v1/projects/p/locations/us-central1/dataStores/vs-1/operations",
        ),
        (
            AI,
            "v1/projects/p/locations/us-central1/publishers/google/models/m:generateContent",
        ),
        (
            ALIAS,
            "v1/projects/p/locations/us-central1/publishers/google/models/m:generateContent",
        ),
    ] {
        let fakes = Fakes::new();
        let response = call_authed(&fakes, request("GET", path)).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(fakes.relay.seen()[0].endpoint, tail);
    }
}

#[tokio::test]
async fn the_discovery_path_is_not_captured_by_the_generic_route() {
    let fakes = Fakes::new();
    fakes.store.found(vector_store(
        "vs-1",
        r#"{"vertex_project":"store-project"}"#,
    ));
    let response = call_authed(&fakes, request("GET", DISCOVERY)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(fakes.events.names().contains(&"store:vs-1".to_owned()));
    assert!(
        fakes.relay.seen()[0]
            .target
            .starts_with("https://discoveryengine.googleapis.com/")
    );
}

#[tokio::test]
async fn the_vertex_path_requires_the_authenticated_caller() {
    let fakes = Fakes::new();
    let response = call(fakes.deps(), request("GET", AI)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(fakes.relay.seen().is_empty());
}

#[tokio::test]
async fn the_discovery_path_has_no_auth_dependency() {
    let fakes = Fakes::new();
    let response = call(fakes.deps(), request("GET", DISCOVERY)).await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn an_unregistered_method_is_not_allowed() {
    let fakes = Fakes::new();
    let response = call_authed(&fakes, request("OPTIONS", AI)).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn an_empty_tail_does_not_match() {
    let fakes = Fakes::new();
    let response = call_authed(&fakes, request("GET", "/vertex_ai/")).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
