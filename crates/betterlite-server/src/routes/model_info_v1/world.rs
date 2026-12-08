use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::model_info_v1::Deployment as ModelInfoDeployment;
use betterlite_config::sections::model_visibility::Settings as HealthSettings;
use betterlite_config::types::Config;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_info_v1::error::{ModelInfoError, ROUTER_MISSING};

use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::model_team_scope::postgres::PostgresScopeReads;
use crate::state::ServerState;
use crate::utility_routes::listing::ListingFilters;

// Everything model_info_v1 answers from: the mounted router, the infer flag, the health setting and the proxy's shared state.
pub(super) struct World {
    pub(super) router: Option<Arc<ProxyRouter>>,
    pub(super) infer_model_from_keys: bool,
    pub(super) health: HealthSettings,
    pub(super) filters: ListingFilters,
    pub(super) store: Option<Arc<PostgresStore>>,
    pub(super) availability: Availability,
}

impl World {
    pub(super) fn new(state: &Arc<ServerState>) -> Self {
        let config = &state.config;
        let settings = &config.sections.model_info_v1;
        Self {
            router: build_router(config),
            infer_model_from_keys: settings.infer_model_from_keys,
            health: config.sections.model_visibility,
            filters: ListingFilters::new(
                Arc::new(CallbackCapabilities::default()),
                &config.sections.deployment_catalog.model_group_alias,
            ),
            store: crate::app::spend::cli_writer_store(state),
            availability: Availability::default(),
        }
    }

    // Router.model_list and get_model_list_from_model_alias: the rows and alias rows every listing branch reads.
    pub(super) fn rows(&self) -> Result<(Vec<JsonObject>, Vec<JsonObject>), ModelInfoError> {
        let Some(router) = &self.router else {
            return Err(ModelInfoError::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                ROUTER_MISSING,
            ));
        };
        let snapshot = router.catalog_snapshot();
        let queries = router.catalog_queries(&snapshot);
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
            return Err(ModelInfoError::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                ROUTER_MISSING,
            ));
        };
        let snapshot = router.catalog_snapshot();
        let queries = router.catalog_queries(&snapshot);
        let found = queries.lookup.get_deployment(model_id).map_err(|error| {
            ModelInfoError::message(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
        })?;
        Ok(found.map(DeploymentSpec::to_json))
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

// load_config's Router over the same config, built once when the routes mount.
fn build_router(config: &Config) -> Option<Arc<ProxyRouter>> {
    let mut parts = RouterParts::from_config(config, false);
    lay_over(config, &mut parts.entries);
    match ProxyRouter::build(parts) {
        Ok(router) => Some(Arc::new(router)),
        Err(error) => {
            tracing::error!(%error, "the model info route could not build the router");
            None
        }
    }
}

// The keys RouterParts leaves out that this route's rows carry, by model_list position.
fn lay_over(config: &Config, entries: &mut [ModelEntry]) {
    let settings = &config.sections.model_info_v1;
    let limits = &config.sections.auth_limit_inputs.deployments;
    for (index, entry) in entries.iter_mut().enumerate() {
        if let Some(deployment) = settings.deployments.get(index) {
            lay_info(&mut entry.model_info, deployment);
            if let Some(name) = &deployment.litellm_credential_name {
                entry.litellm_params.insert(
                    "litellm_credential_name".to_owned(),
                    Json::Text(name.clone()),
                );
            }
        }
        if let Some(declared) = limits.get(index) {
            for (key, value) in [
                (
                    "default_api_key_tpm_limit",
                    &declared.default_api_key_tpm_limit,
                ),
                (
                    "default_api_key_rpm_limit",
                    &declared.default_api_key_rpm_limit,
                ),
            ] {
                if let Some(value) = value {
                    entry.litellm_params.insert(key.to_owned(), value.clone());
                }
            }
        }
    }
}

fn lay_info(info: &mut JsonObject, deployment: &ModelInfoDeployment) {
    for (key, value) in [
        ("team_id", &deployment.team_id),
        ("team_public_model_name", &deployment.team_public_model_name),
        ("base_model", &deployment.base_model),
    ] {
        if let Some(text) = value {
            info.insert(key.to_owned(), Json::Text(text.clone()));
        }
    }
    if let Some(discoverable) = deployment.discoverable {
        info.insert("discoverable".to_owned(), Json::Bool(discoverable));
    }
}
