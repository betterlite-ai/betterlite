use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::model_info_v2::overlay::ConfigOverlayPort;
use betterlite_server_mcp::agent_endpoints::agent_models::{
    AgentModelRows, json_row, model_info, model_rows,
};
use tokio_util::task::TaskTracker;

use crate::app::spend::cli_writer_store;
use crate::cache_settings_read::route::stored_cipher;
use crate::db_row_decrypt::warnings::Warnings;
use crate::model_team_scope::lookup::Decryption;
use crate::model_team_scope::postgres::PostgresScopeReads;
use crate::proxy_router::handle::RouterHandle;
use crate::routes::model_info_shared::{build_router, lay_over};
use crate::state::ServerState;

use super::overlay::PendingConfigOverlay;

// Everything GET /v2/model/info answers from: the mounted router, its rows' decryption inputs and the config reload port.
pub(super) struct World {
    pub(super) router: Option<Arc<ProxyRouter>>,
    pub(super) live_router: Arc<RouterHandle>,
    pub(super) store: Option<Arc<PostgresStore>>,
    pub(super) availability: Availability,
    pub(super) cipher: Arc<DbCipher>,
    pub(super) secrets: Arc<SecretLookup>,
    pub(super) environment: Arc<BTreeMap<String, String>>,
    pub(super) warnings: Arc<Warnings>,
    pub(super) overlay: Arc<dyn ConfigOverlayPort>,
}

impl World {
    pub(super) fn new(state: &Arc<ServerState>) -> Self {
        Self {
            router: build_router(&state.config, lay_over, &state.shared),
            live_router: Arc::clone(&state.shared.router),
            store: cli_writer_store(state),
            availability: Availability::default(),
            cipher: stored_cipher(state.config.general_settings.cipher.clone()),
            secrets: Arc::clone(&state.shared.secrets),
            environment: Arc::new(state.shared.environment.clone()),
            warnings: Arc::new(Warnings::default()),
            overlay: Arc::new(PendingConfigOverlay),
        }
    }

    // llm_router.model_list: the router's deployments as the handler copies them.
    pub(super) fn rows(&self) -> Vec<JsonObject> {
        let Some(router) = &self.router else {
            return Vec::new();
        };
        let snapshot = router.catalog_snapshot();
        snapshot
            .models
            .iter()
            .map(DeploymentSpec::to_json)
            .collect()
    }

    pub(super) fn client(&self) -> Option<PrismaClient<'_>> {
        let store = self.store.as_deref()?;
        Some(PrismaClient {
            writer: store,
            reader: store,
            availability: &self.availability,
        })
    }

    // B1216's reads over the proxy's store, absent when no database is configured.
    pub(super) fn team_reads(&self) -> PostgresScopeReads<'_> {
        PostgresScopeReads {
            client: self.client(),
        }
    }

    // ProxyConfig's decryption inputs, shared with B1216's stored-row read.
    pub(super) fn decryption(&self, tasks: &TaskTracker) -> Decryption {
        let cipher = Arc::clone(&self.cipher);
        let secrets = Arc::clone(&self.secrets);
        let environment = Arc::clone(&self.environment);
        let warnings = Arc::clone(&self.warnings);
        Decryption {
            cipher,
            secrets,
            environment,
            warnings,
            tasks: tasks.clone(),
        }
    }
}

// One request's view of the shared world: its task tracker and the agent services /v2/model/info appends rows from.
pub(super) struct RequestWorld {
    pub(super) world: Arc<World>,
    pub(super) tasks: TaskTracker,
    pub(super) agents: Option<AgentModelRows>,
}

impl RequestWorld {
    // append_agents_to_model_info over the caller's agents, run after the sort and before the filters.
    pub(super) async fn append_agents(
        &self,
        mut rows: Vec<JsonObject>,
        auth: &UserAPIKeyAuth,
    ) -> Vec<JsonObject> {
        let Some(agents) = self.agents.as_ref() else {
            return rows;
        };
        let access = agents.access.as_ref();
        let registry = agents.registry.as_ref();
        let infos = model_rows(access, registry, auth, "v2/model/info", model_info).await;
        rows.extend(infos.into_iter().map(json_row));
        rows
    }
}
