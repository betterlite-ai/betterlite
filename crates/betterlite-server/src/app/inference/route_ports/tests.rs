#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::Request;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_server_base::auth_context::testing::master_caller;
use tower::ServiceExt as _;

use super::rerank_router;
use crate::api::rerank_routes::routes;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const RERANKED: &str = r#"{"id":"provider-id","results":[{"index":1,"relevance_score":0.2},{"index":0,"relevance_score":0.9}],"usage":{"total_tokens":5}}"#;
const RERANK_BODY: &str = r#"{"model":"primary","query":"q","documents":["a","b"]}"#;

// the primary group falls back to the backup group, each with one hosted vLLM deployment at its own mock upstream
fn fallback_server(primary: SocketAddr, backup: SocketAddr) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: primary\n    model_info:\n      id: primary-one\n    litellm_params:\n      model: hosted_vllm/primary-rerank\n      api_base: http://{primary}\n  - model_name: backup\n    model_info:\n      id: backup-one\n    litellm_params:\n      model: hosted_vllm/backup-rerank\n      api_base: http://{backup}\nrouter_settings:\n  num_retries: 0\n  fallbacks: [{{primary: [backup]}}]\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let state = state_for(&config);
    let construction = RouterConstruction::default();
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, construction)
            .unwrap()
    );
    state
}

#[tokio::test]
async fn rerank_retries_the_next_deployment() {
    let failing = reply(
        "500 fixture",
        &JSON_HEADERS,
        r#"{"error":"upstream broke"}"#,
    );
    let primary = serve(failing, Duration::ZERO).unwrap();
    let backup = serve(
        reply("200 fixture", &JSON_HEADERS, RERANKED),
        Duration::ZERO,
    )
    .unwrap();
    let state = fallback_server(primary.address, backup.address);
    let request = Request::post("/v1/rerank")
        .header("host", "proxy.local")
        .header("content-type", "application/json")
        .body(Body::from(RERANK_BODY))
        .unwrap();
    let response = routes(&state, Some(rerank_router(&state)))
        .layer(Extension(master_caller()))
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let answer: RerankResponse = serde_json::from_slice(&bytes).unwrap();
    let order: Vec<i64> = answer
        .results
        .unwrap_or_default()
        .iter()
        .map(|result| result.index)
        .collect();
    assert_eq!(order, [1, 0]);
    let failed = primary.finish().unwrap();
    assert!(failed.body.contains("primary-rerank"), "{}", failed.body);
    let answered = backup.finish().unwrap();
    assert!(answered.body.contains("backup-rerank"), "{}", answered.body);
}
