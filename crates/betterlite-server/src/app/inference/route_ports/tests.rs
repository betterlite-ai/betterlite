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

use crate::routes::tests::state_for;
use crate::routes::{rerank, responses};
use crate::state::ServerState;

const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const RERANKED: &str = r#"{"id":"provider-id","results":[{"index":1,"relevance_score":0.2},{"index":0,"relevance_score":0.9}],"usage":{"total_tokens":5}}"#;
const RERANK_BODY: &str = r#"{"model":"primary","query":"q","documents":["a","b"]}"#;

// the primary group falls back to the backup group, each with one hosted vLLM deployment at its own mock upstream
fn fallback_server(primary: SocketAddr, backup: SocketAddr) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: primary\n    model_info:\n      id: primary-one\n    litellm_params:\n      model: hosted_vllm/primary-rerank\n      api_base: http://{primary}\n  - model_name: backup\n    model_info:\n      id: backup-one\n    litellm_params:\n      model: hosted_vllm/backup-rerank\n      api_base: http://{backup}\nrouter_settings:\n  num_retries: 0\n  fallbacks: [{{primary: [backup]}}]\n"
    );
    installed(&source)
}

// a server whose startup router was built from the config, as the lifespan builds it
fn installed(source: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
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
    let response = rerank::routes(&state)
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

const RESPONSE: &str = r#"{"id":"resp_quiet","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o","output":[{"type":"message","id":"msg_quiet","status":"completed","role":"assistant","content":[{"type":"output_text","text":"late","annotations":[]}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}"#;

#[tokio::test]
async fn responses_quiet_upstream_gets_a_ping() {
    let created =
        format!(r#"{{"type":"response.created","sequence_number":0,"response":{RESPONSE}}}"#);
    let completed =
        format!(r#"{{"type":"response.completed","sequence_number":1,"response":{RESPONSE}}}"#);
    let events = format!("data: {created}\n\ndata: {completed}\n\n");
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], &events);
    let upstream = serve(answer, Duration::from_millis(1500)).unwrap();
    // only the deployment sets the interval, and only the production generator reads deployments
    let state = installed(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{}/v1\n      api_key: sk-provider\n      keepalive_seconds: 1\n",
        upstream.address
    ));
    let request = Request::post("/v1/responses")
        .header("host", "proxy.local")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"model":"gpt-4o","input":"hello","stream":true}"#,
        ))
        .unwrap();
    let response = responses::routes(&state)
        .layer(Extension(master_caller()))
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(status, 200, "{text}");
    assert!(text.starts_with(": ping\n\n"), "{text}");
    assert!(text.contains(r#""type":"response.completed""#), "{text}");
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /v1/responses HTTP/1.1"
    );
}
