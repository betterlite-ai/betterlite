#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;

use super::services::get_health;
use crate::app::inference::router_completion::tests::install_router;
use crate::routes::tests::{router, state_for};

#[tokio::test]
async fn targeted_strategy_health_probes_its_unhealthy_dependency() {
    let response = reply(
        "401 Unauthorized",
        &[("content-type", "application/json")],
        r#"{"error":{"message":"invalid provider credential","code":"invalid_api_key"}}"#,
    );
    let upstream = serve(response, Duration::ZERO).unwrap();
    let yaml = format!(
        "general_settings:\n  master_key: sk-health-master\nmodel_list:\n  - model_name: strategy\n    litellm_params:\n      model: auto_router/complexity_router\n      complexity_router_config:\n        tiers:\n          SIMPLE: leaf\n    model_info:\n      id: strategy-id\n  - model_name: leaf\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{}/v1\n      api_key: health-provider-fixture\n    model_info:\n      id: leaf-id\n",
        upstream.address
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&yaml)
    .unwrap();
    let state = state_for(&config);
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    assert!(install_router(&state, false));
    let result = get_health(app, "/health?model_id=strategy-id").await;
    assert_eq!(result.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = to_bytes(result.into_body(), 8192_usize).await.unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("tier model 'leaf'")
    );
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
}
