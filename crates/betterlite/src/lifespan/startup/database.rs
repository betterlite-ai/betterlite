use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::first::First;
use super::shared::Shared;
use super::{DATABASE_URL, Runner, migrations};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::config_load::non_llm::LoadedNonLlm;
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::ports::DatabaseSetupInputs;
use crate::startup_checks::database_steps::{OpenDatabase, settings::StartupMasterKey};

pub(super) async fn stop_tracked(tasks: &TaskTracker, cancel: &CancellationToken) {
    cancel.cancel();
    tasks.close();
    tasks.wait().await;
}

pub(super) async fn close_opened(opened: OpenDatabase) {
    let OpenDatabase {
        running,
        handle,
        lifecycle,
        ..
    } = opened;
    lifecycle.stop().await;
    running.shutdown().await;
    drop(handle);
}

// the reader slot fills right after the store slot, so the guardrail rows never see a reader without its writer
fn fill_slots(first: &First, handle: &DatabaseHandle) {
    if first.store_slot.set(Arc::clone(&handle.store)).is_err() {
        tracing::warn!("the database store slot was already filled");
    }
    if first.reader_slot.set(Arc::clone(&handle.reader)).is_err() {
        tracing::warn!("the database reader slot was already filled");
    }
}

// _setup_prisma_client: the store slot fills right after the open, before migrations read the database and the agents load_config filled
pub(super) async fn open(
    runner: &Runner<'_>,
    first: &First,
    shared: &Shared,
    non_llm: &LoadedNonLlm,
    opened: &mut Option<OpenDatabase>,
) -> Result<(), LifespanError> {
    let inputs = &*runner.inputs;
    if !inputs.environment.contains_key(DATABASE_URL) {
        return Ok(());
    }
    let reporter = Arc::clone(&first.failure_alerts);
    let setup = DatabaseSetupInputs {
        config: &inputs.config,
        env: &inputs.environment,
        lookup: shared.secrets.as_ref(),
        master_key: StartupMasterKey::Resolved(inputs.config.general_settings.master_key.as_ref()),
        reporter,
        state: Arc::clone(&first.proxy_state),
        availability: Arc::clone(&first.availability),
    };
    *opened = inputs.startup.database_setup(setup).await?;
    let Some(database) = opened.as_ref() else {
        return Ok(());
    };
    share_store(first, non_llm, database)?;
    inputs
        .startup
        .migrations(&database.handle, &inputs.config)
        .await?;
    migrations::run(
        inputs.startup.as_ref(),
        &database.handle,
        Arc::clone(&non_llm.agents),
    )
    .await;
    Ok(())
}

// the shared store slots and the MCP registry take the opened store before migrations read the database
fn share_store(
    first: &First,
    non_llm: &LoadedNonLlm,
    database: &OpenDatabase,
) -> Result<(), StepError> {
    fill_slots(first, &database.handle);
    non_llm
        .mcp
        .attach_database(RoutedStores::from(&database.handle))
        .map_err(|error| StepError::new("mcp_registry", error))
}
