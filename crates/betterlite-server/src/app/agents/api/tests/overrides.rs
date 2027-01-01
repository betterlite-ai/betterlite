use std::sync::Arc;

use axum::Router;
use axum::http::{Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;

use super::{call, gateway_state};
use crate::routes::tests::router;

fn stored(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn db_override_public_agent_groups() {
    let state = gateway_state("", None);
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    let (_, before) = call(&application, Method::GET, "/v1/agents", None).await;
    assert_eq!(before[0]["litellm_params"]["is_public"], false);
    let overrides = &state.shared.config_sync.runtime_overrides;
    overrides.set("public_agent_groups", stored(r#"["agent-1"]"#));
    let (status, after) = call(&application, Method::GET, "/v1/agents", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after[0]["litellm_params"]["is_public"], true);
    overrides.set("public_agent_groups", stored("[]"));
    let (_, cleared) = call(&application, Method::GET, "/v1/agents", None).await;
    assert_eq!(cleared[0]["litellm_params"]["is_public"], false);
}
