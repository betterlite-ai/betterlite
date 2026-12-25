#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;

use super::in_memory::in_memory_values;
use super::{SharedStateError, assemble, derive};
use crate::state::shared::Shared;

// a test state over the config's audit settings, with the test's routed stores and their writer behind the audit rows and every shared store
pub(crate) fn shared_for(
    config: &Config,
    bundled_catalog: Arc<ModelCatalog>,
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
    routed_db: Option<RoutedStores>,
) -> Result<Shared, SharedStateError> {
    let audit_events = config.sections.audit_events.clone();
    let mut values = in_memory_values(bundled_catalog, client, environment, audit_events)?;
    values.block_unpriced = config.sections.auth_common_checks.block_unpriced;
    values.startup.db = routed_db.as_ref().map(|stores| Arc::clone(&stores.writer));
    values.startup.routed_db = routed_db;
    let derived = derive(&values)?;
    Ok(assemble(values, derived))
}
