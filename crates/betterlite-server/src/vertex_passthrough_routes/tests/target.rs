use axum::http::StatusCode;
use betterlite_models::decisions::Json;

use super::super::core::prepare::encoded_endpoint;
use super::support::{Fakes, call_authed, json_text, parameters, request, with_header};
use crate::vertex_passthrough_auth::router_model::Deployment;

#[tokio::test]
async fn a_locations_route_keeps_its_shape() {
    let fakes = Fakes::new();
    let uri = "/vertex_ai/v1/projects/url-project/locations/us-central1/publishers/google/models/gemini:generateContent";
    let response = call_authed(&fakes, request("GET", uri)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        fakes.relay.seen()[0].target,
        "https://us-central1-aiplatform.googleapis.com/v1/projects/url-project/locations/us-central1/publishers/google/models/gemini:generateContent"
    );
}

#[tokio::test]
async fn a_plain_route_gets_the_version_project_and_location() {
    let fakes = Fakes::new();
    fakes.lookup.returns(Deployment {
        litellm_params: parameters(&[
            (
                "model",
                json_text("vertex_ai/claude-3-5-sonnet-v2@20241022"),
            ),
            ("vertex_project", json_text("router-project")),
            ("vertex_location", json_text("us-central1")),
        ]),
        model_info: None,
    });
    let uri = "/vertex_ai/v1/publishers/google/models/claude:generateContent";
    let response = call_authed(&fakes, request("GET", uri)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = &fakes.relay.seen()[0];
    assert_eq!(
        seen.endpoint,
        "v1/publishers/google/models/claude-3-5-sonnet-v2@20241022:generateContent"
    );
    assert_eq!(
        seen.target,
        "https://us-central1-aiplatform.googleapis.com/v1/projects/router-project/locations/us-central1/publishers/google/models/claude-3-5-sonnet-v2@20241022:generateContent"
    );
}

#[tokio::test]
async fn the_count_tokens_route_drops_anthropic_beta() {
    let fakes = Fakes::new();
    let uri = "/vertex_ai/v1/projects/p/locations/us-central1/publishers/google/models/count-tokens:countTokens";
    let request = with_header(request("POST", uri), "anthropic-beta", "beta-1");
    let response = call_authed(&fakes, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = &fakes.relay.seen()[0];
    assert_eq!(seen.header("anthropic-beta"), None);
    assert_eq!(seen.header("content-type"), Some("application/json"));
}

#[tokio::test]
async fn another_route_keeps_anthropic_beta() {
    let fakes = Fakes::new();
    let uri =
        "/vertex_ai/v1/projects/p/locations/us-central1/publishers/google/models/m:generateContent";
    let request = with_header(request("POST", uri), "anthropic-beta", "beta-1");
    let response = call_authed(&fakes, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        fakes.relay.seen()[0].header("anthropic-beta"),
        Some("beta-1")
    );
}

#[tokio::test]
async fn the_encoded_endpoint_is_the_httpx_path() {
    assert_eq!(
        encoded_endpoint("/v1/things?alt=json#frag").unwrap(),
        "/v1/things"
    );
    assert_eq!(encoded_endpoint("v1/a%2Fb").unwrap(), "v1/a/b");
    assert_eq!(encoded_endpoint("").unwrap(), "/");
}

#[tokio::test]
async fn an_absolute_endpoint_contributes_only_its_path() {
    let fakes = Fakes::new();
    let uri = "/vertex_ai/https%3A%2F%2Fexample.com%2Fv1%2Fprojects%2Fp%2Flocations%2Fus-central1%2Foperations";
    let response = call_authed(&fakes, request("GET", uri)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = &fakes.relay.seen()[0];
    assert_eq!(
        seen.endpoint,
        "https://example.com/v1/projects/p/locations/us-central1/operations"
    );
    assert_eq!(
        seen.target,
        "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/operations"
    );
}
