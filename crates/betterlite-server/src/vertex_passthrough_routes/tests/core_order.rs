use axum::http::StatusCode;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::support::{
    Fakes, call, call_authed, json_text, parameters, request, vector_store, with_caller,
    with_header,
};
use crate::vertex_passthrough_auth::router_model::Deployment;

const URI: &str = "/vertex_ai/discovery/v1/projects/url-project/locations/us-central1/dataStores/vs-1/models/claude:generateContent";

fn deployment(params: &[(&str, Json)], model_info: Option<Json>) -> Deployment {
    Deployment {
        litellm_params: parameters(params),
        model_info,
    }
}

#[tokio::test]
async fn the_key_check_uses_the_virtual_key_string() {
    for (headers, expected) in [
        (vec![], ""),
        (vec![("authorization", "Bearer sk-auth")], "Bearer sk-auth"),
        (
            vec![
                ("x-litellm-api-key", "sk-litellm"),
                ("authorization", "Bearer sk-auth"),
            ],
            "Bearer sk-litellm",
        ),
    ] {
        let fakes = Fakes::new();
        let mut request = request("POST", URI);
        for (name, value) in headers {
            request = with_header(request, name, value);
        }
        let response = call_authed(&fakes, request).await;
        assert_eq!(response.status(), StatusCode::OK, "{expected}");
        let events = fakes.events.names();
        assert_eq!(events[0], format!("key:{expected}"));
        let accepted = events
            .iter()
            .find_map(|event| event.strip_prefix("key-accepted:").map(str::to_owned))
            .unwrap();
        assert_eq!(fakes.relay.seen()[0].auth, accepted, "{expected}");
    }
}

#[tokio::test]
async fn the_vector_store_override_precedes_the_router_model() {
    let fakes = Fakes::new();
    fakes.store.found(vector_store(
        "vs-1",
        r#"{"vertex_project":"store-project","vertex_location":"store-loc"}"#,
    ));
    fakes.lookup.returns(deployment(
        &[
            (
                "model",
                json_text("vertex_ai/claude-3-5-sonnet-v2@20241022"),
            ),
            ("vertex_project", json_text("router-project")),
            ("vertex_location", json_text("europe-west4")),
        ],
        Some(Json::Object(parameters(&[("id", json_text("dep-1"))]))),
    ));
    let response = call_authed(&fakes, request("POST", URI)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let events = fakes.events.names();
    assert!(events.contains(&"lookup:claude".to_owned()));
    assert!(events.contains(&"credentials:router-project:europe-west4".to_owned()));
    assert!(!events.contains(&"credentials:store-project:store-loc".to_owned()));
    let seen = &fakes.relay.seen()[0];
    assert_eq!(
        seen.endpoint,
        "v1/projects/url-project/locations/us-central1/dataStores/vs-1/models/claude-3-5-sonnet-v2@20241022:generateContent"
    );
    assert_eq!(
        seen.target,
        "https://discoveryengine.googleapis.com/v1/projects/router-project/locations/europe-west4/dataStores/vs-1/models/claude-3-5-sonnet-v2@20241022:generateContent"
    );
    assert_eq!(seen.model_info.as_deref(), Some(r#"{"id":"dep-1"}"#));
}

#[tokio::test]
async fn an_empty_model_info_is_not_stored() {
    let fakes = Fakes::new();
    fakes.store.found(vector_store(
        "vs-1",
        r#"{"vertex_project":"store-project","vertex_location":"europe-west4"}"#,
    ));
    fakes.lookup.returns(deployment(
        &[(
            "model",
            json_text("vertex_ai/claude-3-5-sonnet-v2@20241022"),
        )],
        Some(Json::Object(JsonObject::new())),
    ));
    let response = call_authed(&fakes, request("POST", URI)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(fakes.relay.seen()[0].model_info, None);
}

#[tokio::test]
async fn a_route_without_a_model_never_asks_the_router() {
    let fakes = Fakes::new();
    fakes.lookup.returns(deployment(
        &[("vertex_project", json_text("router-project"))],
        None,
    ));
    let uri = "/vertex_ai/discovery/v1/projects/url-project/locations/us-central1/dataStores/vs-1/operations";
    let response = call_authed(&fakes, request("GET", uri)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        !fakes
            .events
            .names()
            .iter()
            .any(|event| event.starts_with("lookup:"))
    );
}

#[tokio::test]
async fn without_a_router_the_model_is_left_alone() {
    let fakes = Fakes::new();
    let response = call(
        fakes.deps_without_lookup(),
        with_caller(request("POST", URI)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        fakes.relay.seen()[0].endpoint,
        "v1/projects/url-project/locations/us-central1/dataStores/vs-1/models/claude:generateContent"
    );
    assert!(
        !fakes
            .events
            .names()
            .iter()
            .any(|event| event.starts_with("lookup:"))
    );
}
