#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::source::CatalogStore;

use super::in_memory::in_memory_values;
use super::{SharedStateError, assemble, derive};
use crate::server::inputs::StartupOutputs;
use crate::state::shared::Shared;

// Route tests can inject either stores alone or a serving pool with its matching reconnect.
pub(crate) trait DatabaseFixture {
    fn install(self, startup: &mut StartupOutputs);
}

impl DatabaseFixture for Option<RoutedStores> {
    fn install(self, startup: &mut StartupOutputs) {
        startup.db = self.as_ref().map(|stores| Arc::clone(&stores.writer));
        startup.routed_db = self;
        startup.db_reconnect = None;
    }
}

// a test state over the config's audit settings, with the test's routed stores and their writer behind the audit rows and every shared store
pub(crate) fn shared_for<Database>(
    config: &Config,
    model_cost: Arc<CatalogStore>,
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
    database: Database,
) -> Result<Shared, SharedStateError>
where
    Database: DatabaseFixture,
{
    let audit_events = config.sections.audit_events.clone();
    let mut values = in_memory_values(model_cost, client, environment, audit_events)?;
    values.block_unpriced = config.sections.auth_common_checks.block_unpriced;
    database.install(&mut values.startup);
    let derived = derive(&values)?;
    Ok(assemble(values, derived))
}
