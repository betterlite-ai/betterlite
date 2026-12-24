use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_server_inference::router_preview_validation::catalog::build_auto_router_catalog;
use betterlite_server_mcp::proxy_config_state::supported_db_objects::should_load_db_object;
use chrono::Utc;

use super::error::DeploymentSyncError;
use super::{DeploymentSync, GENERAL_SETTINGS, LOAD_MODELS, PREFETCHED, lock};
use crate::cleanup_schedule::trigger::ScheduleContext;
use crate::db_config_overlay::general::{
    CleanupInputs, CleanupTarget, EffectPorts, apply_general_settings_row,
};

// sync_ui_settings_to_general_settings: the settings read lands before the lock, so a saved flag reaches the other pods at once
pub(super) async fn sync_ui_settings(sync: &DeploymentSync, db: Option<PrismaClient<'_>>) {
    let mut state = sync.ports.overlay.lock().await;
    sync.ports
        .ui_settings
        .sync_ui_settings(db, &mut state)
        .await;
    drop(state);
}

// add_deployment_locked's body: the config params warm first, then the rows, credentials, router, general settings and other objects
pub(super) async fn reconcile(
    sync: &DeploymentSync,
    db: Option<PrismaClient<'_>>,
    still_desired: &mut Option<BTreeSet<String>>,
) -> Result<(), DeploymentSyncError> {
    sync.ports.config_params.prefetch(&PREFETCHED).await;
    let load_models = {
        let state = sync.ports.overlay.lock().await;
        let live = state.live_config();
        let config = live.lock().await;
        let load = should_load_db_object(&config.general_settings, LOAD_MODELS);
        drop(config);
        drop(state);
        load
    };
    let rows = if load_models {
        sync.ports.rows.read_model_rows(db).await
    } else {
        None
    };
    if let Some(found) = &rows {
        let catalog = build_auto_router_catalog(found, sync.data.cipher.as_ref());
        *lock(&sync.catalog) = catalog;
    }
    sync.sync_credentials(db).await;
    if load_models {
        super::router_sync::update_llm_router(sync, rows.as_deref(), db, still_desired).await?;
    }
    let general_row = sync.ports.config_params.read(GENERAL_SETTINGS).await?;
    if let Some(row) = general_row {
        apply_general_settings(sync, &row).await?;
    }
    sync.ports.objects.sync_non_llm_objects().await;
    Ok(())
}

// _update_general_settings: B8379's row application, with the scheduler and the cache the effects own
async fn apply_general_settings(
    sync: &DeploymentSync,
    row: &JsonValue,
) -> Result<(), DeploymentSyncError> {
    let mut state = sync.ports.overlay.lock().await;
    // an empty slot is LiteLLM's stopped scheduler, which the cleanup hook leaves alone
    let mut guard = match sync.data.effects.scheduler.get() {
        Some(scheduler) => Some(scheduler.lock().await),
        None => None,
    };
    let scheduler = match guard.as_mut() {
        Some(held) => CleanupTarget::Live(&mut **held),
        None => CleanupTarget::Pending,
    };
    let context = ScheduleContext {
        stagger: &sync.data.effects.stagger,
        identity: &sync.data.effects.identity,
        now: Utc::now(),
        timezone: sync.data.effects.timezone.as_deref(),
        database: &sync.data.effects.timezones,
    };
    let cleanup = CleanupInputs {
        scheduler,
        context: &context,
        job: Arc::clone(&sync.data.effects.job),
    };
    let ports = EffectPorts {
        cache: sync.data.effects.cache.as_ref(),
        plugins: sync.data.effects.plugins.as_ref(),
    };
    let outcome = apply_general_settings_row(
        &mut state,
        row,
        cleanup,
        &ports,
        sync.data.installer.as_ref(),
    )
    .await;
    drop(state);
    drop(guard);
    outcome?;
    Ok(())
}
