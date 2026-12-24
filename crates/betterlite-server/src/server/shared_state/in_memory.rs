use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::startup::process_environment;
use betterlite_config::sections::audit_events::Settings as AuditEventsSettings;
use betterlite_config::types::Config;
use betterlite_core::stream_log_assembly::LoggedStreamAssembler;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_vertex::gemini_response::logging::transform;
use tokio_util::task::TaskTracker;

use super::{SharedStateError, SharedValues, assemble, derive};
use crate::admission_control::in_flight::InFlightRequests;
use crate::health_readiness::shutdown_state::{InFlightCounter, ShutdownState};
use crate::server::inputs::StartupOutputs;
use crate::state::shared::Shared;

fn in_memory_values(
    bundled_catalog: Arc<ModelCatalog>,
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
    audit_events: AuditEventsSettings,
) -> Result<SharedValues, SharedStateError> {
    Ok(SharedValues {
        catalog: bundled_catalog,
        client,
        environment,
        stream_assembler: Arc::new(ChatStreamAssembler),
        startup: StartupOutputs::in_memory()
            .map_err(|source| SharedStateError::InMemory(Box::new(source)))?,
        tasks: TaskTracker::new(),
        // the in-memory values have no database to settle a reservation
        reservations_enabled: false,
        audit_events,
        block_unpriced: false,
    })
}

pub(crate) fn shared(
    bundled_catalog: Arc<ModelCatalog>,
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
) -> Result<Shared, SharedStateError> {
    let values = in_memory_values(
        bundled_catalog,
        client,
        environment,
        AuditEventsSettings::default(),
    )?;
    let derived = derive(&values)?;
    Ok(assemble(values, derived))
}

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

// the process environment and the config's drain timeout, over in-memory lifespan values
pub fn shared_from_process(
    config: &Config,
    executor: &ChatExecutor,
    python_hooks: Arc<PythonHooks>,
) -> Result<Arc<Shared>, SharedStateError> {
    let mut startup = StartupOutputs::in_memory()
        .map_err(|source| SharedStateError::InMemory(Box::new(source)))?;
    startup.python_hooks = python_hooks;
    let counter: Arc<dyn InFlightCounter> = Arc::<InFlightRequests>::clone(&startup.in_flight);
    let drain = config.sections.health_readiness.graceful_shutdown_timeout;
    startup.shutdown = Arc::new(ShutdownState::new(counter, drain));
    let values = SharedValues {
        catalog: Arc::clone(&executor.bundled_catalog),
        client: executor.client.clone(),
        environment: process_environment(),
        stream_assembler: Arc::new(LoggedStreamAssembler {
            chat: ChatStreamAssembler,
            gemini: transform,
        }),
        startup,
        tasks: TaskTracker::new(),
        reservations_enabled: false,
        audit_events: config.sections.audit_events.clone(),
        block_unpriced: config.sections.auth_common_checks.block_unpriced,
    };
    let derived = derive(&values)?;
    Ok(Arc::new(assemble(values, derived)))
}
