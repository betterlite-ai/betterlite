use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::model_visibility::Settings as HealthSettings;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::cooldown_state::health::DeploymentHealthCache;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_info_v1::error::{ModelInfoError, ROUTER_MISSING};

use crate::app::spend::cli_writer_store;
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::model_team_scope::postgres::PostgresScopeReads;
use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;
use crate::utility_routes::listing::ListingFilters;

// Everything model_info_v1 answers from: the proxy's router handle, the infer flag, the health setting and the proxy's shared state.
pub(super) struct World {
    pub(super) routers: Arc<RouterHandle>,
    pub(super) infer_model_from_keys: bool,
    pub(super) health: HealthSettings,
    // the routing Runtime's health cache and whether an allowed_fails_policy hides nothing, as the router reads them
    pub(super) health_states: Option<Arc<DeploymentHealthCache>>,
    pub(super) allowed_fails_policy: bool,
    pub(super) filters: ListingFilters,
    pub(super) store: Option<Arc<PostgresStore>>,
    pub(super) availability: Availability,
}

impl World {
    pub(super) fn new(state: &Arc<ServerState>) -> Self {
        let config = &state.config;
        let settings = &config.sections.model_info_v1;
        Self {
            routers: Arc::clone(&state.shared.router),
            infer_model_from_keys: settings.infer_model_from_keys,
            health: config.sections.model_visibility,
            health_states: state
                .token_limits
                .as_ref()
                .map(|runtime| Arc::clone(&runtime.health)),
            allowed_fails_policy: config
                .sections
                .cooldown_decisions
                .allowed_fails_policy
                .is_some(),
            filters: ListingFilters::new(
                Arc::new(CallbackCapabilities::default()),
                &config.sections.deployment_catalog.model_group_alias,
            ),
            store: cli_writer_store(state),
            availability: Availability::default(),
        }
    }

    // B1216's reads, present only when a database is configured.
    pub(super) fn team_reads(&self) -> Option<PostgresScopeReads<'_>> {
        let store = self.store.as_deref()?;
        Some(PostgresScopeReads {
            client: Some(PrismaClient {
                writer: store,
                reader: store,
                availability: &self.availability,
            }),
        })
    }
}

// One request's view: the world and the router it read from the handle once, so a row and its enrichment come from one router.
pub(super) struct RequestWorld {
    pub(super) world: Arc<World>,
    pub(super) router: Option<Arc<ProxyRouter>>,
}

impl RequestWorld {
    pub(super) fn loaded_router(&self) -> Result<&Arc<ProxyRouter>, ModelInfoError> {
        self.router
            .as_ref()
            .ok_or_else(|| ModelInfoError::error(StatusCode::INTERNAL_SERVER_ERROR, ROUTER_MISSING))
    }

    // Router.model_list and get_model_list_from_model_alias: the rows and alias rows every listing branch reads.
    pub(super) fn rows(&self) -> Result<(Vec<JsonObject>, Vec<JsonObject>), ModelInfoError> {
        // an empty handle lists nothing, so the pipeline's loaded check answers MODEL_LIST_MISSING first
        let Some(router) = &self.router else {
            return Ok((Vec::new(), Vec::new()));
        };
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let queries = router.catalog_queries(&snapshot, &indexes);
        let rows = snapshot
            .models
            .iter()
            .map(DeploymentSpec::to_json)
            .collect();
        let aliases = queries
            .lookup
            .list_from_alias(None)
            .map_err(|error| {
                ModelInfoError::message(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
            })?
            .iter()
            .map(DeploymentSpec::to_json)
            .collect();
        Ok((rows, aliases))
    }

    // Router.get_deployment: the id index answers the last row registered under the id.
    pub(super) fn deployment(&self, model_id: &str) -> Result<Option<JsonObject>, ModelInfoError> {
        let Some(router) = &self.router else {
            return Ok(None);
        };
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let queries = router.catalog_queries(&snapshot, &indexes);
        let found = queries.lookup.get_deployment(model_id).map_err(|error| {
            ModelInfoError::message(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
        })?;
        Ok(found.map(DeploymentSpec::to_json))
    }
}
