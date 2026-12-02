#![cfg(test)]

use std::collections::BTreeMap;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use tower::ServiceExt as _;

use super::routes;
use crate::api::responses_input_tokens::COMPACT_PATHS;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::routes::tests::state_for;

const ROUTE_CONFIG: &str = "model_list:\n  - model_name: compact-test\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: https://upstream.mock\n      api_key: sk-upstream\ngeneral_settings:\n  master_key: sk-route-test\n";
const COMPACT_BODY: &str = r#"{"model":"gpt-4o","input":"Hello"}"#;
const NOT_BUILT: &str = "the acompact_responses processor is not built yet";

// B014 and B934 replace the unbuilt port; until then every mounted compact alias answers its 500
#[tokio::test]
async fn every_compact_alias_reports_the_unbuilt_processor() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(ROUTE_CONFIG)
    .unwrap();
    let state = state_for(&config);
    let router = routes(&state);
    for path in COMPACT_PATHS {
        let request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json")
            .extension(master_caller())
            .body(Body::from(COMPACT_BODY))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["detail"], NOT_BUILT);
    }
}
