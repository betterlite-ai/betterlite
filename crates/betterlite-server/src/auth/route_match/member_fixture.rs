#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;

use crate::proxy_router::tests::router_from_config;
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

pub(super) async fn model_state(database: &CatalogDatabase) -> Arc<ServerState> {
    database.execute(TEAM_SEED).await;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        r#"
general_settings:
  master_key: sk-test
  database_url: "{}"
  store_model_in_db: true
model_list:
  - model_name: small
    litellm_params: {{model: openai/gpt-4o-mini, api_key: sk-small}}
  - model_name: large
    litellm_params: {{model: openai/gpt-4o, api_key: sk-large}}
"#,
        database.url()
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
