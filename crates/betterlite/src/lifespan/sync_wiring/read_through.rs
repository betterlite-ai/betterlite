use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::shared_ports::agents::ProxyDbObjects;
use betterlite_server_base::registry_read_through::RegistryReadThrough;
use betterlite_server_base::registry_read_through::resyncs::ModelResync;
use betterlite_server_base::route_read_through::ModelReadThrough;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;

use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::model_read_through::DeploymentModelSync;

pub struct ReadThroughInputs<'inputs> {
    pub database: Option<&'inputs DatabaseHandle>,
    pub deployment_sync: &'inputs Arc<DeploymentSync>,
    pub router: &'inputs Arc<RouterHandle>,
    pub reconcile_lock: &'inputs ModelReconcileLock,
    // Started.proxy_config, the state the model routes gate the read-through on
    pub proxy_config: &'inputs Arc<ProxyConfigState>,
}

// _attempt_db_model_read_through answers false while prisma_client is None, so there is no read-through without a database
#[must_use]
pub fn build_read_through(inputs: &ReadThroughInputs<'_>) -> Option<Arc<dyn ModelReadThrough>> {
    let database = inputs.database?;
    let sync = DeploymentModelSync {
        stores: RoutedStores::from(database),
        router: Arc::clone(inputs.router),
        sync: Arc::clone(inputs.deployment_sync),
        lock: inputs.reconcile_lock.clone(),
    };
    let db = ProxyDbObjects {
        config: Arc::clone(inputs.proxy_config),
        has_client: true,
    };
    let read_through: Arc<dyn ModelReadThrough> =
        Arc::new(RegistryReadThrough::new(ModelResync { sync, db }));
    Some(read_through)
}
