use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::audit_events::Settings as AuditEventsSettings;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_models::source::CatalogStore;
use tokio_util::task::TaskTracker;

use super::{SharedStateError, SharedValues, assemble, derive};
use crate::server::inputs::StartupOutputs;
use crate::state::shared::Shared;

pub(super) fn in_memory_values(
    model_cost: Arc<CatalogStore>,
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
    audit_events: AuditEventsSettings,
) -> Result<SharedValues, SharedStateError> {
    let startup = StartupOutputs::in_memory(&model_cost)
        .map_err(|source| SharedStateError::InMemory(Box::new(source)))?;
    Ok(SharedValues {
        model_cost,
        client,
        environment,
        stream_assembler: Arc::new(ChatStreamAssembler),
        startup,
        tasks: TaskTracker::new(),
        // the in-memory values have no database to settle a reservation
        reservations_enabled: false,
        audit_events,
        block_unpriced: false,
    })
}

pub(crate) fn shared(
    model_cost: Arc<CatalogStore>,
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
) -> Result<Shared, SharedStateError> {
    let values = in_memory_values(
        model_cost,
        client,
        environment,
        AuditEventsSettings::default(),
    )?;
    let derived = derive(&values)?;
    Ok(assemble(values, derived))
}
