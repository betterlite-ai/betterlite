use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::model_info_v1::Deployment as ModelInfoDeployment;
use betterlite_config::types::Config;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::model_info_v2::overlay::ConfigOverlayPort;
use tokio_util::task::TaskTracker;

use crate::app::spend::cli_writer_store;
use crate::cache_settings_read::route::stored_cipher;
use crate::db_row_decrypt::warnings::Warnings;
use crate::model_team_scope::lookup::Decryption;
use crate::model_team_scope::postgres::PostgresScopeReads;
use crate::shared_ports::secrets::production_secret_lookup;
use crate::state::ServerState;

use super::overlay::PendingConfigOverlay;

// Everything GET /v2/model/info answers from: the mounted router, its rows' decryption inputs and the config reload port.
pub(super) struct World {
    pub(super) router: Option<Arc<ProxyRouter>>,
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
            router: build_router(&state.config),
            store: cli_writer_store(state),
            availability: Availability::default(),
            cipher: stored_cipher(state.config.general_settings.cipher.clone()),
            secrets: Arc::new(production_secret_lookup(&state.shared.environment)),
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

// One request's view of the shared world: the server tracker its secret reads register with, so shutdown drains them.
pub(super) struct RequestWorld {
    pub(super) world: Arc<World>,
    pub(super) tasks: TaskTracker,
}

// load_config's Router over the same config, built once when the routes mount.
fn build_router(config: &Config) -> Option<Arc<ProxyRouter>> {
    let mut parts = RouterParts::from_config(config, false);
    lay_over(config, &mut parts.entries);
    match ProxyRouter::build(parts) {
        Ok(router) => Some(Arc::new(router)),
        Err(error) => {
            tracing::error!(%error, "the model info v2 route could not build the router");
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
        let Some(declared) = limits.get(index) else {
            continue;
        };
        for (key, limit) in [
            (
                "default_api_key_tpm_limit",
                &declared.default_api_key_tpm_limit,
            ),
            (
                "default_api_key_rpm_limit",
                &declared.default_api_key_rpm_limit,
            ),
        ] {
            if let Some(value) = limit {
                entry.litellm_params.insert(key.to_owned(), value.clone());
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
