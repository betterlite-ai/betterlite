use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::source::CatalogSnapshot;

use super::support::{Fakes, call_authed, json_text, parameters, request};
use crate::vertex_passthrough_auth::router_model::Deployment;

const URI: &str = "/vertex_ai/v1/projects/p/locations/us-central1/publishers/google/models/router-alias:generateContent";
const SWAPPED: &str =
    r#"{"swapped-vertex-model": {"litellm_provider": "anthropic", "mode": "chat"}}"#;

// a bare router model resolves over the map the store holds when the request arrives, so the swap renames the endpoint
#[tokio::test]
async fn vertex_resolution_follows_a_swapped_cost_map() {
    let fakes = Fakes::new();
    fakes.lookup.returns(Deployment {
        litellm_params: parameters(&[("model", json_text("swapped-vertex-model"))]),
        model_info: None,
    });
    let before = call_authed(&fakes, request("GET", URI)).await;
    assert_eq!(before.status(), StatusCode::OK);
    let catalog = ModelCatalog::parse(SWAPPED.as_bytes(), UnknownFields::Reject).unwrap();
    fakes
        .model_cost
        .store(Arc::new(CatalogSnapshot::from(Arc::new(catalog))));
    let after = call_authed(&fakes, request("GET", URI)).await;
    assert_eq!(after.status(), StatusCode::OK);
    let seen = fakes.relay.seen();
    assert_eq!(
        seen[0].endpoint,
        "v1/projects/p/locations/us-central1/publishers/google/models/router-alias:generateContent"
    );
    assert_eq!(
        seen[1].endpoint,
        "v1/projects/p/locations/us-central1/publishers/google/models/swapped-vertex-model:generateContent"
    );
}
