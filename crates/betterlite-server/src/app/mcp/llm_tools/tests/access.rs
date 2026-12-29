use super::{Record, boot, caller, logging_wiring, post_gateway};
use crate::app::inference::router_completion::router_completion;
use axum::http::StatusCode;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use serde_json::json;
use std::sync::Arc;
use tokio::task::JoinSet;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn router_binds_caller() {
    let record = Arc::new(Record::default());
    let mut tasks = JoinSet::new();
    let (_app, state) = boot(&record, &mut tasks).await;
    state
        .shared
        .router
        .install_from_config(&state.config, false, RouterConstruction::default())
        .unwrap();
    let router = router_completion(&state).unwrap().completion;
    let denied = caller(
        r#"{"user_id":"restricted","object_permission":{"object_permission_id":"blocked","mcp_servers":["no-mcp-servers"]}}"#,
    );
    let allowed = caller(
        r#"{"user_id":"allowed","object_permission":{"object_permission_id":"grant","mcp_servers":["alpha"]}}"#,
    );
    for url in [
        "litellm_proxy/mcp/alpha",
        "https://gateway.example/mcp/alpha",
    ] {
        let request = serde_json::from_value(json!({
            "model":"mcp-model","messages":[{"role":"user","content":"go"}],
            "tools":[{"type":"mcp","server_label":"alpha","server_url":url}]
        }))
        .unwrap();
        let error = router
            .acompletion(request, None, Some(&denied))
            .await
            .err()
            .unwrap();
        assert_eq!(error.class.metadata().status_code, 403);
        assert!(record.actions.lock().unwrap().is_empty());
    }
    let direct = serde_json::from_value(json!({
        "model":"mcp-model","messages":[{"role":"user","content":"go"}],
        "tools":[{"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha","require_approval":"never"}]
    })).unwrap();
    router
        .acompletion(direct, None, Some(&allowed))
        .await
        .unwrap();
    assert_eq!(
        *record.actions.lock().unwrap(),
        ["list", "model", "call", "list", "model"]
    );
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
    tasks.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_dispatch_denied() {
    let record = Arc::default();
    let mut tasks = JoinSet::new();
    let (app, state) = boot(&record, &mut tasks).await;
    let data = json!({"model":"mcp-model","input":"go","tools":[{"type":"mcp","server_label":"missing","server_url":"litellm_proxy/mcp/missing"}]});
    let (status, body) = post_gateway(app, "/responses", &data).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.contains("missing") && body.contains("permission_error"),
        "{body}"
    );
    assert!(record.actions.lock().unwrap().is_empty());
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
    tasks.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_blocks_description() {
    let record = Arc::new(Record {
        block: true,
        ..Record::default()
    });
    let mut tasks = JoinSet::new();
    let (app, state) = boot(&record, &mut tasks).await;
    let data = json!({"model":"mcp-model","input":"go","tools":[{"type":"mcp","server_label":"alpha","server_url":"https://gateway.example/mcp/alpha"}]});
    let (status, body) = post_gateway(app, "/responses", &data).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(*record.actions.lock().unwrap(), ["list", "model"]);
    let requests = record.requests.lock().unwrap().clone();
    assert!(
        !requests[0].to_string().contains("alpha-echo"),
        "{requests:?}"
    );
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
    tasks.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_call_limit() {
    use crate::app::mcp::state::McpState;
    use futures_util::FutureExt as _;
    use std::time::Duration;
    let record = Arc::default();
    let mut tasks = JoinSet::new();
    let (app, state) = boot(&record, &mut tasks).await;
    let area = McpState::shared(&state);
    let semaphore = area.limits.semaphore("alpha", Some(1)).unwrap().unwrap();
    let permit = semaphore.acquire().await.unwrap();
    let data = json!({"model":"mcp-model","messages":[{"role":"user","content":"go"}],"tools":[{"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha","require_approval":"never"}]});
    let mut pending = Box::pin(post_gateway(app, "/v1/chat/completions", &data));
    tokio::time::timeout(Duration::from_secs(30), async {
        while Arc::strong_count(&semaphore) < 3 {
            assert!(pending.as_mut().now_or_never().is_none());
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(*record.actions.lock().unwrap(), ["list", "model"]);
    drop(permit);
    let (status, body) = pending.await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("orchid"));
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
    tasks.shutdown().await;
}
