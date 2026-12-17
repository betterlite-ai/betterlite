use std::collections::BTreeMap;

use betterlite_config::sections::settings::{DbRow, JsonValue};
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::router_runtime_settings::target::RouterSettingsTarget;

use super::DeploymentSync;
use super::error::DeploymentSyncError;
use super::lock;
use crate::db_config_overlay::state::settings_mapping;

const ROUTING_GROUPS: &str = "routing_groups";

// _add_router_settings_from_db_config: the row lands in its store, and the resolved settings reach the live router
pub(super) async fn add_router_settings_from_db(
    sync: &DeploymentSync,
    db: Option<PrismaClient<'_>>,
) -> Result<(), DeploymentSyncError> {
    if db.is_none() || !sync.ports.router.exists() {
        return Ok(());
    }
    let row = sync.ports.config_params.read("router_settings").await?;
    let resolved = {
        let state = sync.ports.overlay.lock().await;
        let live = state.live_config();
        let mut config = live.lock().await;
        config
            .router_settings
            .apply_db_row(DbRow::RouterSettings, settings_mapping(row.as_ref()));
        let resolved = config.router_settings.resolved();
        drop(config);
        drop(state);
        resolved
    };
    if resolved.is_empty() {
        return Ok(());
    }
    apply_router_settings(sync, &resolved)
}

// _apply_router_settings: everything else first, then routing_groups alone, whose failure is the one that is logged and skipped
fn apply_router_settings(
    sync: &DeploymentSync,
    settings: &BTreeMap<String, JsonValue>,
) -> Result<(), DeploymentSyncError> {
    let groups = settings.get(ROUTING_GROUPS).cloned();
    let others: Vec<(String, JsonValue)> = settings
        .iter()
        .filter(|(name, _value)| name.as_str() != ROUTING_GROUPS)
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let mut runtime = lock(&sync.router_settings);
    sync.ports
        .router
        .with_settings_target(&mut |target: &mut dyn RouterSettingsTarget| {
            runtime.update_settings(target, &others)
        })?;
    let Some(routing_groups) = groups else {
        return Ok(());
    };
    let pair = [(ROUTING_GROUPS.to_owned(), routing_groups)];
    let outcome =
        sync.ports
            .router
            .with_settings_target(&mut |target: &mut dyn RouterSettingsTarget| {
                runtime.update_settings(target, &pair)
            });
    match outcome {
        Ok(()) => Ok(()),
        Err(RouterSettingsError::Target { name, message }) => {
            tracing::error!(
                "Ignoring invalid router_settings.routing_groups from config/DB, all other router settings still apply. Fix the routing groups in the Admin UI to load them: {name}: {message}"
            );
            Ok(())
        }
        Err(other) => Err(DeploymentSyncError::from(other)),
    }
}
