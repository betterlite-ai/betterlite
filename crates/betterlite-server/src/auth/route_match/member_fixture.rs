#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use betterlite_server_management::model_capability_slot::SlotTransaction as _;
use betterlite_server_management::model_capability_slot::postgres::Pinned;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;
use futures_util::future::join;
use serde::Deserialize;
use tokio::time::{sleep, timeout};
use tower::ServiceExt as _;

use crate::proxy_router::tests::router_from_config;
use crate::routes;
use crate::routes::tests::{CatalogDatabase, ServingDatabase, executor_and_shared};
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;

const TEAM_SEED: &str = r#"
INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, admins, members, members_with_roles, models, team_member_permissions)
VALUES ('research','Research',ARRAY[]::text[],ARRAY['ann','bob'],
        '[{"user_id":"ann","role":"user"},{"user_id":"bob","role":"user"}]'::jsonb,
        ARRAY['small','large'],ARRAY['/auto_router/manage']),
       ('foreign','Foreign',ARRAY[]::text[],ARRAY[]::text[],'[]'::jsonb,ARRAY['small'],ARRAY[]::text[]);
INSERT INTO "LiteLLM_TeamMembership" (team_id,user_id) VALUES ('research','ann'),('research','bob');
"#;

// The binary installs the real deployment sync. The route fixture reports only configured and committed ids.
struct Committed {
    writer: Arc<PostgresStore>,
    configured: BTreeSet<String>,
}

impl DeploymentSyncPort for Committed {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(ready(()))
    }

    fn add_with_outcome(&self) -> Pin<Box<dyn Future<Output = ReconcileOutcome> + Send + '_>> {
        Box::pin(async move {
            let client = self.writer.session().await.unwrap();
            let sql = r#"SELECT model_id FROM "LiteLLM_ProxyModelTable""#;
            let ids = client.query(sql, &[]).await.unwrap();
            let mut live = self.configured.clone();
            live.extend(ids.iter().map(|row| row.get::<_, String>(0)));
            ReconcileOutcome {
                still_desired: None,
                live_after: Some(live),
            }
        })
    }

    fn add_deployment_locked(&self) -> Pin<Box<dyn Future<Output = ReconcileOutcome> + Send + '_>> {
        self.add_with_outcome()
    }
}

pub(super) async fn model_state(
    database: &CatalogDatabase,
    public_routes: &[&str],
) -> Arc<ServerState> {
    database.execute(TEAM_SEED).await;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        r#"
general_settings:
  master_key: sk-test
  database_url: "{}"
  public_routes: {}
  store_model_in_db: true
model_list:
  - model_name: small
    litellm_params: {{model: openai/gpt-4o-mini, api_key: sk-small}}
  - model_name: large
    litellm_params: {{model: openai/gpt-4o, api_key: sk-large}}
"#,
        database.url(),
        serde_json::to_string(public_routes).unwrap()
    ))
    .unwrap();
    let url = config.sections.database_urls.config_url.as_ref().unwrap();
    let serving = ServingDatabase::new(&config, Arc::clone(&database.pool), url);
    let writer = Arc::clone(&serving.stores.writer);
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), serving);
    let router = router_from_config(&config, false);
    let configured = router.catalog_snapshot().id_index.keys().cloned().collect();
    assert!(shared.router.install(router));
    shared.model_sync.deployment_sync = Arc::new(Committed { writer, configured });
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    *state.virtual_key_auth.central_ports.router.lock().unwrap() =
        Some(Arc::clone(&state.shared.router_views));
    assert!(Slot::install(&state).await.is_some());
    state
}

pub(super) const MEMBER_CREATE: &str = r#"{
    "model_name":"advisor",
    "model_info":{"team_id":"research"},
    "litellm_params":{
        "model":"auto_router/complexity_router",
        "complexity_router_default_model":"small",
        "complexity_router_config":{
            "tiers":{"SIMPLE":["small"],"MEDIUM":["small"],"COMPLEX":["large"],"REASONING":["large"]},
            "classifier_type":"heuristic","default_model":"small"
        }
    }
}"#;
pub(super) const MEMBER_PATCH: &str =
    r#"{"litellm_params":{"complexity_router_default_model":"large"}}"#;
pub(super) const ANN: &str =
    r#"{"user_id":"ann","user_role":"internal_user","team_id":"research"}"#;

pub(super) async fn model_write(
    app: &Router,
    path: &str,
    caller: &str,
    body: &str,
    expected: StatusCode,
) -> Bytes {
    let builder = if path == "/model/new" {
        Request::post(path)
    } else {
        Request::patch(path)
    };
    let request = builder
        .extension(caller_through_key_stage(caller))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, expected, "{bytes:?}");
    bytes
}

#[derive(Deserialize)]
pub(super) struct RouterRow {
    pub model_id: String,
    pub model_info: RouterMarker,
}

#[derive(Deserialize)]
pub(super) struct RouterMarker {
    pub member_auto_router: bool,
}

// Holding the capability lock lets the test change the grants after the first check without racing the handler.
pub(super) async fn change_before_lock<Write, Change>(
    database: &CatalogDatabase,
    write: Write,
    sql: &str,
    change_catalog: Change,
) -> Bytes
where
    Write: Future<Output = Bytes>,
    Change: FnOnce(),
{
    let mut client = database.pool.session().await.unwrap();
    let transaction = client.transaction().await.unwrap();
    let pinned = Pinned {
        transaction: &transaction,
    };
    pinned.advisory_lock().await.unwrap();
    let change = async {
        let waiting = "SELECT 1 FROM pg_locks WHERE locktype='advisory' AND NOT granted
            AND database=(SELECT oid FROM pg_database WHERE datname=current_database())";
        while transaction.query(waiting, &[]).await.unwrap().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
        transaction.batch_execute(sql).await.unwrap();
        change_catalog();
        transaction.commit().await.unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(20), join(write, change))
        .await
        .unwrap();
    result
}

pub(super) async fn edit_target() -> (CatalogDatabase, Router, String) {
    let database = CatalogDatabase::open(3).await;
    let state = model_state(&database, &[]).await;
    let app = routes::tests::router(state, Router::new(), Router::new());
    let created = model_write(&app, "/model/new", ANN, MEMBER_CREATE, StatusCode::OK).await;
    let row: RouterRow = serde_json::from_slice(&created).unwrap();
    let path = format!("/model/{}/update", row.model_id);
    (database, app, path)
}
