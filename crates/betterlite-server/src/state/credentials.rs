use std::sync::Arc;

use betterlite_config::credentials::{CredentialValue, CredentialValues};
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_router::deployment_credentials::resolve::deployment_credentials;
use betterlite_server_management::credential_store::CredentialStore;
use tokio::sync::OnceCell;

use crate::cache_settings_read::route::stored_cipher;
use crate::credentials::lookup::{DeploymentCredentials, DeploymentLookup};
use crate::credentials::registry::CredentialRegistry;
use crate::credentials::state::CredentialState;
use crate::proxy_router::handle::RouterHandle;
use crate::router_views::view::RouterView;
use crate::spend::log_payload::metadata::row_json;
use crate::state::shared::Shared;

use self::store::Store;

mod store;
mod tests;

pub struct Slot {
    registry: Arc<CredentialRegistry>,
    cipher: Arc<DbCipher>,
    store: Option<Arc<Store>>,
    initial_load: Option<OnceCell<()>>,
    router: Arc<RouterHandle>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        // Startup loads the pass-through snapshot separately. A database refresh may already have populated the registry.
        let missing = config
            .sections
            .credential_list
            .credentials
            .iter()
            .filter(|item| {
                shared
                    .credentials
                    .find_credential(&item.credential_name)
                    .is_none()
            })
            .cloned()
            .collect();
        shared.credentials.upsert_credentials(missing);
        let store = shared.db.as_ref().map(|db| {
            Arc::new(Store {
                db: Arc::clone(db),
                availability: Availability::default(),
                publish: redis_config_change_publisher(shared.redis.usage.clone()),
            })
        });
        Self {
            registry: Arc::clone(&shared.credentials),
            cipher: stored_cipher(config.general_settings.cipher.clone()),
            store,
            initial_load: config
                .sections
                .model_patch
                .store_model_in_db
                .then(OnceCell::new),
            router: Arc::clone(&shared.router),
        }
    }

    pub(crate) fn handlers(&self) -> CredentialState {
        let lookup = self
            .router
            .get()
            .map(|router| -> Arc<dyn DeploymentLookup> { Arc::new(RouterView { router }) });
        CredentialState {
            registry: Arc::clone(&self.registry),
            cipher: Arc::clone(&self.cipher),
            store: self
                .store
                .clone()
                .map(|store| -> Arc<dyn CredentialStore> { store }),
            lookup,
        }
    }

    // The slot is built synchronously. Finish its database load before the first credential read or write.
    pub(crate) async fn initialize(&self) {
        let (Some(load), Some(store)) = (&self.initial_load, &self.store) else {
            return;
        };
        load.get_or_init(|| async {
            match store.load(&self.cipher).await {
                Ok(items) => self.registry.upsert_credentials(items),
                Err(_error) => tracing::warn!(
                    "could not load stored credentials, keeping configured credentials"
                ),
            }
        })
        .await;
    }
}

// ProxyRouter and this port both live outside the server, so the server's own router view implements it
impl DeploymentLookup for RouterView {
    fn deployment_credentials(&self, model_id: &str) -> Option<DeploymentCredentials> {
        let snapshot = self.router.catalog_snapshot();
        let indexes = self.router.indexes_snapshot();
        let queries = self.router.catalog_queries(&snapshot, &indexes);
        let deployment = queries.lookup.get_deployment(model_id).ok()??;
        let params = deployment_credentials(&snapshot, model_id).ok()??;
        let values = params
            .fields
            .into_iter()
            .map(|(key, value)| (key, CredentialValue::from(row_json(value))))
            .collect();
        Some(DeploymentCredentials {
            model_name: deployment.model_name.clone(),
            credential_values: CredentialValues(values),
        })
    }
}
