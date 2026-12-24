mod tests;

use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_db::auxiliary_repository::repository::PrismaTableRepository;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::resource_repository::model::ProxyModelBinding;
use betterlite_db::resource_repository::table::ResourceActions;
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::shared_ports::agents::ProxyDbObjects;
use betterlite_server_base::registry_read_through::resyncs::{
    ModelKey, ModelResync, ModelRow, ModelSync,
};
use betterlite_server_base::registry_read_through::{RegistryReadThrough, ResyncError};
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;

use crate::deployment_sync::DeploymentSync;

pub type ModelsReadThrough = RegistryReadThrough<ModelResync<DeploymentModelSync, ProxyDbObjects>>;

// _resync_model_deployments: the rows add_deployment loads, over the router and the reconcile lock the deployment sync already holds
pub struct DeploymentModelSync {
    // the startup database as prisma_client.db routes it, so the row reads follow the reader degrade
    pub stores: RoutedStores,
    pub router: Arc<RouterHandle>,
    pub sync: Arc<DeploymentSync>,
    pub lock: ModelReconcileLock,
}

impl ModelSync for DeploymentModelSync {
    // LiteLLM's find_many(where={model_name: key}) then {model_id: key}, decoded as stored and decrypted later by add_rows
    async fn find_rows(&self, by: ModelKey<'_>) -> Result<Vec<ModelRow>, ResyncError> {
        let (column, value) = match by {
            ModelKey::Name(name) => ("model_name", name),
            ModelKey::Id(id) => ("model_id", id),
        };
        let repository = PrismaTableRepository::new(
            Some(self.stores.client()),
            redis_config_change_publisher(None),
            ProxyModelBinding,
        );
        let access = repository.access().map_err(|source| ResyncError::Failed {
            message: source.to_string(),
        })?;
        let rows = ResourceActions::<ProxyModelBinding>::new(access)
            .find_by::<JsonData>(column, value)
            .await
            .map_err(|source| ResyncError::Failed {
                message: source.to_string(),
            })?;
        rows.into_iter()
            .map(|row| {
                ProxyModelTable::try_from(row).map_err(|source| ResyncError::Failed {
                    message: source.to_string(),
                })
            })
            .collect()
    }

    fn router_exists(&self) -> impl Future<Output = bool> + Send {
        ready(self.router.get().is_some())
    }

    // proxy_config.add_deployment rebuilt the router only when this handle names one, and the caller reads the handle
    async fn add_deployments_from_db(&self) -> Result<bool, ResyncError> {
        let _outcome = self.sync.add_deployment(Some(self.stores.client())).await;
        Ok(self.router.get().is_some())
    }

    // the credential sync and _add_deployment run under the one lock the scheduled reconcile uses, so its delete cannot interleave
    async fn add_rows_to_router(&self, rows: Vec<ModelRow>) -> Result<(), ResyncError> {
        let _guard = self.lock.lock().await;
        self.sync.sync_credentials(Some(self.stores.client())).await;
        self.sync
            .add_rows(rows)
            .await
            .map_err(|source| ResyncError::Failed {
                message: source.to_string(),
            })
    }
}
