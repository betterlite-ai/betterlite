#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_db::auth_reconnect::clock::SystemClock;
use betterlite_db::auth_reconnect::serving::{ServingEngine, ServingReconnect};
use betterlite_db::database_refresh::handle::PoolProvider as _;
use betterlite_db::database_refresh::native::NativePoolProvider;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::source::CatalogStore;
use secrecy::ExposeSecret as _;

use super::in_memory::in_memory_values;
use super::{SharedStateError, assemble, derive};
use crate::server::inputs::StartupOutputs;
use crate::state::shared::Shared;

// Configured fixtures use the same pool for the writer and its reconnect, while a separately seeded replica stays the read target.
pub(crate) fn serving_database(
    startup: &mut StartupOutputs,
    config: &Config,
    environment: &BTreeMap<String, String>,
) {
    let configured = config
        .sections
        .database_urls
        .cli_writer_url(environment, &startup.live_secrets.lookup)
        .unwrap();
    let Some(url) = configured.filter(|value| !value.expose_secret().is_empty()) else {
        return;
    };
    let pool = Arc::new(NativePoolProvider.build(&url, None).unwrap());
    let mut stores = RoutedStores::writer_only(Arc::new(pool.store()));
    if let Some(given) = startup.routed_db.take() {
        if !Arc::ptr_eq(&given.reader, &given.writer) {
            stores.reader = given.reader;
        }
        stores.availability = given.availability;
    }
    let engine = ServingEngine {
        pool,
        availability: Arc::clone(&stores.availability),
        reader: None,
    };
    startup.db = Some(Arc::clone(&stores.writer));
    startup.routed_db = Some(stores);
    startup.db_reconnect = Some(Arc::new(ServingReconnect::new(
        engine,
        config.sections.auth_reconnect,
        Arc::new(SystemClock),
        Some(url),
    )));
}

// a test state over the config's audit settings, with the test's routed stores and their writer behind the audit rows and every shared store
pub(crate) fn shared_for(
    config: &Config,
    model_cost: Arc<CatalogStore>,
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
    routed_db: Option<RoutedStores>,
) -> Result<Shared, SharedStateError> {
    let audit_events = config.sections.audit_events.clone();
    let mut values = in_memory_values(model_cost, client, environment, audit_events)?;
    values.block_unpriced = config.sections.auth_common_checks.block_unpriced;
    values.startup.db = routed_db.as_ref().map(|stores| Arc::clone(&stores.writer));
    values.startup.routed_db = routed_db;
    serving_database(&mut values.startup, config, &values.environment);
    let derived = derive(&values)?;
    Ok(assemble(values, derived))
}
