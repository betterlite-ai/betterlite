use axum::http::StatusCode;
use betterlite_auth::passthrough::caller_headers::error::VERTEX_MISSING_CREDENTIAL;

use super::support::{
    Fakes, body_text, call, call_authed, detail_envelope, error_envelope, request,
    request_without_credential,
};

const LOCATION_REQUIRED: &str = "No Vertex AI location for this request. Include /projects/<project>/locations/<location>/ in the \
     route, set vertex_location in default_vertex_config (or DEFAULT_VERTEXAI_LOCATION), or add the \
     model to model_list with use_in_pass_through: true.";

#[tokio::test]
async fn the_discovery_host_ignores_the_location() {
    let fakes = Fakes::new();
    let uri = "/vertex_ai/discovery/v1/projects/p/locations/BAD_LOCATION/operations";
    let response = call(fakes.deps(), request("GET", uri)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        fakes.relay.seen()[0]
            .target
            .starts_with("https://discoveryengine.googleapis.com/")
    );
}

#[tokio::test]
async fn a_missing_location_is_the_exact_400_detail() {
    let fakes = Fakes::new();
    let uri = "/vertex_ai/v1/publishers/google/models/m:generateContent";
    let response = call_authed(&fakes, request("GET", uri)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        detail_envelope(&body_text(response).await).detail,
        LOCATION_REQUIRED
    );
    assert!(fakes.relay.seen().is_empty());
}

#[tokio::test]
async fn the_host_follows_the_location() {
    for (location, host) in [
        (
            "us-central1",
            "https://us-central1-aiplatform.googleapis.com/",
        ),
        ("us", "https://aiplatform.us.rep.googleapis.com/"),
        ("global", "https://aiplatform.googleapis.com/"),
    ] {
        let fakes = Fakes::new();
        let uri = format!(
            "/vertex_ai/v1/projects/p/locations/{location}/publishers/google/models/m:generateContent"
        );
        let response = call_authed(&fakes, request("GET", &uri)).await;
        assert_eq!(response.status(), StatusCode::OK, "{location}");
        assert!(fakes.relay.seen()[0].target.starts_with(host), "{location}");
    }
}

#[tokio::test]
async fn an_invalid_location_is_the_internal_server_error() {
    let fakes = Fakes::new();
    let uri = "/vertex_ai/v1/projects/p/locations/BAD_LOCATION/publishers/google/models/m:generateContent";
    let response = call_authed(&fakes, request("GET", uri)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let error = error_envelope(&body_text(response).await).error;
    assert_eq!(error.message, "Internal server error");
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(error.param, None);
    assert_eq!(error.code, None);
    assert!(fakes.relay.seen().is_empty());
}

#[tokio::test]
async fn a_missing_caller_credential_is_the_401_before_the_location() {
    let fakes = Fakes::new();
    let uri = "/vertex_ai/v1/publishers/google/models/m:generateContent";
    let response = call_authed(&fakes, request_without_credential("GET", uri)).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        detail_envelope(&body_text(response).await).detail,
        VERTEX_MISSING_CREDENTIAL
    );
}
