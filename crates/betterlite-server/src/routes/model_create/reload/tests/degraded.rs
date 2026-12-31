use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use betterlite_server_management::model_team_assignment::types::ModelEviction;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;
use serde::Deserialize;
use tower::ServiceExt as _;

use crate::proxy_router::tests::router_over;
use crate::routes::tests::{ReplicaPair, executor_and_shared};
use crate::routes::{model_create, model_patch};
use crate::state::ServerState;

const NEW_MODEL: &str = r#"{"model_name":"fresh","litellm_params":{"model":"openai/gpt-4o","api_key":"sk-upstream"},"model_info":{"id":"target"}}"#;

// A sync port whose reconcile answers a fixed outcome, so a route's verdict depends only on what it handed the write.
struct Scripted {
    outcome: Mutex<ReconcileOutcome>,
}

impl Scripted {
    fn answer(&self) -> ReconcileOutcome {
        self.outcome
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl DeploymentSyncPort for Scripted {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }

    fn add_with_outcome(&self) -> Pin<Box<dyn Future<Output = ReconcileOutcome> + Send + '_>> {
        Box::pin(async move { self.answer() })
    }

    fn add_deployment_locked(&self) -> Pin<Box<dyn Future<Output = ReconcileOutcome> + Send + '_>> {
        Box::pin(async move { self.answer() })
    }
}

impl ModelEviction for Scripted {
    fn remove_catalog_entries(&self, _ids: &BTreeSet<String>) {}

    fn delete_deployment(&self, _id: &str) {}
}

// the written model is live, and so is the one this pod served before
fn healthy() -> ReconcileOutcome {
    ReconcileOutcome {
        still_desired: None,
        live_after: Some(BTreeSet::from(["old".to_owned(), "target".to_owned()])),
    }
}

// the written model is live, but the previously served and still desired one is gone
fn degraded() -> ReconcileOutcome {
    ReconcileOutcome {
        still_desired: Some(BTreeSet::from(["old".to_owned(), "target".to_owned()])),
        live_after: Some(BTreeSet::from(["target".to_owned()])),
    }
}

fn served(pair: &ReplicaPair, outcome: ReconcileOutcome) -> (Arc<ServerState>, Arc<Scripted>) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: fixture-master, store_model_in_db: true}\n")
    .unwrap();
    let (executor, mut shared) =
        executor_and_shared(&config, BTreeMap::new(), Some(pair.stores.clone()));
    let entries = serde_json::from_str(r#"[{"model_name":"fast","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"old","db_model":true}}]"#).unwrap();
    assert!(shared.router.install(router_over(&config, entries)));
    let sync = Arc::new(Scripted {
        outcome: Mutex::new(outcome),
    });
    shared.model_sync.deployment_sync = Arc::<Scripted>::clone(&sync);
    shared.model_sync.eviction = Arc::<Scripted>::clone(&sync);
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    (Arc::new(state), sync)
}

async fn send(app: Router, method: Method, uri: &str, body: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .extension(master_caller())
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[derive(Deserialize)]
struct Reply {
    error: Failure,
}

#[derive(Deserialize)]
struct Failure {
    message: String,
    #[serde(rename = "type")]
    kind: String,
    code: String,
}

fn assert_degraded(status: StatusCode, body: &str) {
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let reply: Reply = serde_json::from_str(body).unwrap();
    assert_eq!(reply.error.kind, "internal_server_error");
    assert_eq!(reply.error.code, "500");
    assert!(
        reply
            .error
            .message
            .contains("Previously served model id(s) old are also no longer being served"),
        "{}",
        reply.error.message
    );
}

#[tokio::test]
async fn create_answers_500_when_the_reload_drops_a_served_model() {
    let pair = ReplicaPair::open().await;
    let (state, _sync) = served(&pair, degraded());
    let app = model_create::routes(&state);
    let (status, body) = send(app, Method::POST, "/model/new", NEW_MODEL).await;
    assert_degraded(status, &body);
    pair.close().await;
}

#[tokio::test]
async fn patch_answers_500_when_the_reload_drops_a_served_model() {
    let pair = ReplicaPair::open().await;
    let (state, sync) = served(&pair, healthy());
    let created = send(
        model_create::routes(&state),
        Method::POST,
        "/model/new",
        NEW_MODEL,
    )
    .await;
    assert_eq!(created.0, StatusCode::OK, "{}", created.1);
    *sync.outcome.lock().unwrap_or_else(PoisonError::into_inner) = degraded();
    let (status, body) = send(
        model_patch::routes(&state),
        Method::PATCH,
        "/model/target/update",
        r#"{"litellm_params":{"temperature":0.5}}"#,
    )
    .await;
    assert_degraded(status, &body);
    pair.close().await;
}
