#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_auth::auth_read::table::AuthReadError;
use betterlite_auth::membership_load::error::{MembershipLoadError, MembershipReadFailure};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::member_router_writes::error::MemberRouterError;
use betterlite_server_management::model_capability_slot::SlotTransaction as _;
use betterlite_server_management::model_capability_slot::postgres::Pinned;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use betterlite_server_management::model_write_fields::teams::{TeamRows as _, WriterTeamRows};
use betterlite_server_ops::cache_settings_read::route::stored_cipher;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;
use futures_util::future::join;
use serde::Deserialize;
use tokio::time::{sleep, timeout};
use tower::ServiceExt as _;

use super::member_seeds::{ANN, MEMBER_CREATE, TEAM_SEED};
use super::member_write::{Members, Submission};
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::tests::router_from_config;
use crate::routes;
use crate::routes::tests::{CatalogDatabase, ServingDatabase, executor_and_shared};
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;
use crate::state::shared::routed_stores;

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

pub(super) async fn member_app(size: usize) -> (CatalogDatabase, Router) {
    let database = CatalogDatabase::open(size).await;
    let state = model_state(&database, &[]).await;
    let app = routes::tests::router(state, Router::new(), Router::new());
    (database, app)
}

pub(super) async fn edit_target() -> (CatalogDatabase, Router, String) {
    let (database, app) = member_app(3).await;
    let created = model_write(&app, "/model/new", ANN, MEMBER_CREATE, StatusCode::OK).await;
    let row: RouterRow = serde_json::from_slice(&created).unwrap();
    let path = format!("/model/{}/update", row.model_id);
    (database, app, path)
}

pub(super) async fn assert_no_models(database: &CatalogDatabase) {
    let client = database.pool.session().await.unwrap();
    let rows = client
        .query(r#"SELECT model_id FROM "LiteLLM_ProxyModelTable""#, &[])
        .await
        .unwrap();
    assert!(rows.is_empty());
}

pub(super) struct Policy {
    state: Arc<ServerState>,
    teams: WriterTeamRows,
    cipher: Arc<DbCipher>,
    actor: UserAPIKeyAuth,
    pub(super) caller: TeamCaller,
    pub(super) team: LiteLLMTeamTable,
}

impl Policy {
    pub(super) async fn load(database: &CatalogDatabase) -> Self {
        let state = model_state(database, &[]).await;
        let teams = WriterTeamRows {
            stores: routed_stores(&state).unwrap(),
        };
        let team = teams.find_team("research").await.unwrap().unwrap();
        let cipher = stored_cipher(state.config.general_settings.cipher.clone());
        let context = caller_through_key_stage(ANN);
        let actor = context.principal.source_key.0.unwrap();
        let caller = TeamCaller::try_from(&actor).unwrap();
        Self {
            state,
            teams,
            cipher,
            actor,
            caller,
            team,
        }
    }

    pub(super) fn bind<'policy>(
        &'policy self,
        caller: &'policy TeamCaller,
        submitted: Option<&'policy [u8]>,
    ) -> Members<'policy> {
        let input = submitted.map(|body| Submission {
            actor: &self.actor,
            body,
        });
        Members::bind(&self.state, &self.teams.stores, &self.cipher, caller, input)
    }
}

pub(super) fn read_timed_out(error: &MemberRouterError) -> bool {
    let MemberRouterError::MembershipRead(MembershipLoadError::Read(
        MembershipReadFailure::Table { source },
    )) = error
    else {
        return false;
    };
    matches!(
        source.as_ref(),
        AuthReadError::Lookup(DbLookupError::Deadline(_))
    )
}

pub(super) async fn membership_outage<Write>(
    database: &CatalogDatabase,
    write: Write,
    locked: bool,
) -> Bytes
where
    Write: Future<Output = Bytes>,
{
    let outage = r#"ALTER TABLE "LiteLLM_TeamMembership" RENAME TO missing_membership"#;
    if locked {
        change_before_lock(database, write, outage, || {}).await
    } else {
        database.execute(outage).await;
        write.await
    }
}

pub(super) fn add_config_name(router: &ProxyRouter) {
    let mut snapshot = router.catalog.write().unwrap();
    let models = &mut Arc::make_mut(&mut snapshot).models;
    let mut configured = models.first().unwrap().clone();
    "advisor".clone_into(&mut configured.model_name);
    models.push(configured);
}

pub(super) fn mark_last_as_stale(router: &ProxyRouter) {
    let mut snapshot = router.catalog.write().unwrap();
    let models = &mut Arc::make_mut(&mut snapshot).models;
    let stale = models.last_mut().unwrap();
    stale
        .model_info
        .insert("db_model".to_owned(), Json::Bool(true));
}
