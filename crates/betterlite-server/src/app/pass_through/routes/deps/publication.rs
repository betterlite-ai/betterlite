use std::collections::{BTreeMap, BTreeSet};
use std::mem::take;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::pass_through_registry::PassThroughRouteType;
use betterlite_config::sections::settings::{
    DbRow, JsonValue, Section, SettingsStore, settings_store::Resolution,
};
use betterlite_db::budget_permission_rows::JsonData;
use serde::Deserialize as _;
use tokio::runtime::Handle;
use tokio::time::timeout;

use super::config::{FileEndpoints, file_endpoints};
use super::resolution::check_files;
use super::writes::{Snapshot, Writer};
use crate::audit_events::enums::AuditAction;
use crate::config_fields::error::ConfigFieldError;
use crate::config_fields::ports::ConfigFieldCaller;
use crate::config_fields::write::record_change;
use crate::endpoints::passthrough_config_reads::caller::CallerAccess;
use crate::endpoints::passthrough_config_reads::db_read::PASS_THROUGH_FIELD;
use crate::endpoints::passthrough_config_reads::ports::{GeneralSettingsReader, SettingsReadError};
// ast-grep-ignore: no-long-names - B8520 names the shared installer
use crate::endpoints::passthrough_config_writes::initialize::initialize_pass_through_endpoints_in_db as initialize;
use crate::passthrough::route_registration::{PassThroughRoutes, SharedPassThroughRoutes};

const AUDIT_WAIT: Duration = Duration::from_secs(10);

#[async_trait]
impl GeneralSettingsReader for Snapshot {
    async fn general_setting(
        &self,
        _name: &str,
        _access: CallerAccess,
    ) -> Result<Option<JsonData>, SettingsReadError> {
        JsonData::deserialize(&self.endpoints)
            .map(Some)
            .map_err(|_invalid| SettingsReadError::Unavailable)
    }
}

pub(crate) async fn publish(writer: &Writer, snapshot: &Snapshot) -> Result<(), ConfigFieldError> {
    if writer.applied.load(Ordering::Acquire) >= snapshot.version {
        return Ok(());
    }
    timeout(writer.publish_wait, install(writer, snapshot))
        .await
        .map_err(|_elapsed| ConfigFieldError::Internal)?
}

async fn install(writer: &Writer, snapshot: &Snapshot) -> Result<(), ConfigFieldError> {
    let shared = &writer.state.shared;
    if let Some(db) = &shared.general_settings.state.database {
        db.store.invalidate_general().await;
    }
    let sync = &shared.config_sync;
    let input = snapshot.clone();
    let files = FileEndpoints {
        entries: file_endpoints(&shared.proxy_config),
    };
    let (staged, visible) = writer
        .resolve(move |secrets, env| {
            let staged = SharedPassThroughRoutes::default();
            let visible = beside_file(&input.endpoints, &files, &env)?;
            let install = initialize(&input, &staged, &files, &secrets, &env);
            Handle::current().block_on(install).map_err(|error| {
                tracing::error!(%error, "could not install committed pass-through routes");
                ConfigFieldError::Internal
            })?;
            Ok((staged, visible))
        })
        .await?;
    let mut live = sync.live_config.lock().await;
    if writer.applied.load(Ordering::Acquire) >= snapshot.version {
        return Ok(());
    }
    merge(&mut live.general_settings, &snapshot.endpoints, visible)?;
    sync.policy.field_revision.fetch_add(1, Ordering::Release);
    sync.policy.publish(&live);
    let mut next = staged.lock().unwrap_or_else(PoisonError::into_inner);
    let table = &sync.pass_through.routes;
    let mut routes = table.lock().unwrap_or_else(PoisonError::into_inner);
    reconcile(&mut routes, &mut next);
    writer.applied.store(snapshot.version, Ordering::Release);
    Ok(())
}

fn reconcile(routes: &mut PassThroughRoutes, next: &mut PassThroughRoutes) {
    // Removed registrations leave their installed methods and their positions in Starlette.
    for (_, entry) in &next.registry.registrations {
        let path = match entry.route_type {
            PassThroughRouteType::Exact => entry.path.clone(),
            PassThroughRouteType::Subpath => format!("{}/{{subpath:path}}", entry.path),
        };
        let methods = entry.methods.iter().cloned().collect::<BTreeSet<_>>();
        if routes
            .table
            .add_route_if_not_exists(path.clone(), methods.clone())
        {
            routes.remembered.insert((path, methods), None);
        }
    }
    let prior = &routes.registry.registrations;
    next.registry.registrations.sort_by_cached_key(|(key, _)| {
        prior
            .iter()
            .position(|(old, _)| old == key)
            .unwrap_or(prior.len())
    });
    routes.registry.registrations = take(&mut next.registry.registrations);
    routes.endpoints = take(&mut next.endpoints);
    routes.openai_routes = take(&mut next.openai_routes);
}

pub(crate) fn record(
    writer: &Writer,
    caller: &ConfigFieldCaller,
    before: JsonValue,
    after: JsonValue,
) {
    let Ok(slot) = Arc::clone(&writer.audits).try_acquire_owned() else {
        tracing::error!("Failed Creating audit log: the audit queue is full");
        return;
    };
    let sink = Arc::clone(&writer.audit);
    let actor = caller.clone();
    let insert = async move {
        let change = record_change(&sink, &actor, AuditAction::Updated, &before, &after);
        if timeout(AUDIT_WAIT, change).await.is_err() {
            tracing::error!("Failed Creating audit log: the insert timed out");
        }
        drop(slot);
    };
    drop(writer.tasks.spawn(insert));
}

fn merge(
    store: &mut SettingsStore,
    stored: &JsonValue,
    visible: JsonValue,
) -> Result<(), ConfigFieldError> {
    let mut row = BTreeMap::new();
    for (name, _) in store.iter() {
        if Section::GeneralSettings.row_for(name) == DbRow::GeneralSettings
            && let Resolution::Db(value) = store.resolution(name)
        {
            row.insert(name.to_owned(), value.clone());
        }
    }
    row.insert(PASS_THROUGH_FIELD.to_owned(), stored.clone());
    store.apply_db_row(DbRow::GeneralSettings, row);
    store
        .insert(PASS_THROUGH_FIELD, visible)
        .map_err(|_owned| ConfigFieldError::Internal)
}

fn beside_file(
    stored: &JsonValue,
    files: &FileEndpoints,
    env: &BTreeMap<String, String>,
) -> Result<JsonValue, ConfigFieldError> {
    check_files(stored, env)?;
    let mut visible = stored.as_array().cloned().unwrap_or_default();
    let count = visible.len();
    for file in &files.entries {
        let item = serde_json::to_value(file).map_err(|_invalid| ConfigFieldError::Internal)?;
        if let Some(headers) = item.get("headers") {
            check_files(headers, env)?;
        }
        if !visible
            .iter()
            .take(count)
            .any(|entry| entry.get("path") == item.get("path"))
        {
            visible.push(item);
        }
    }
    Ok(JsonValue::Array(visible))
}
