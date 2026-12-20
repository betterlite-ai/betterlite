mod tests;

use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_db::auxiliary_repository::repository::{PrismaClient, PrismaTableRepository};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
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
    pub store: Arc<PostgresStore>,
    pub availability: Arc<Availability>,
    pub router: Arc<RouterHandle>,
    pub sync: Arc<DeploymentSync>,
    pub lock: ModelReconcileLock,
}

impl DeploymentModelSync {
    // prisma_client over the store and replica state the deployment sync reads its rows with
    fn client(&self) -> PrismaClient<'_> {
        PrismaClient {
            writer: self.store.as_ref(),
            reader: self.store.as_ref(),
            availability: self.availability.as_ref(),
        }
    }
}

impl ModelSync for DeploymentModelSync {
    // LiteLLM's find_many(where={model_name: key}) then {model_id: key}, decoded as stored and decrypted later by add_rows
    async fn find_rows(&self, by: ModelKey<'_>) -> Result<Vec<ModelRow>, ResyncError> {
        let (column, value) = match by {
            ModelKey::Name(name) => ("model_name", name),
            ModelKey::Id(id) => ("model_id", id),
        };
        let repository = PrismaTableRepository::new(
            Some(self.client()),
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
        let _outcome = self.sync.add_deployment(Some(self.client())).await;
        Ok(self.router.get().is_some())
    }

    // the credential sync and _add_deployment run under the one lock the scheduled reconcile uses, so its delete cannot interleave
    async fn add_rows_to_router(&self, rows: Vec<ModelRow>) -> Result<(), ResyncError> {
        let _guard = self.lock.lock().await;
        self.sync.sync_credentials(Some(self.client())).await;
        self.sync
            .add_rows(rows)
            .await
            .map_err(|source| ResyncError::Failed {
                message: source.to_string(),
            })
    }
}
