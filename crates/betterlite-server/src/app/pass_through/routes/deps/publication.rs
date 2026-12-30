use std::collections::BTreeMap;
use std::mem::swap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::settings::{
    DbRow, JsonValue, Section, SettingsStore, settings_store::Resolution,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::table_ops::ConfigParamInvalidator as _;
use betterlite_server_ops::config_param_cache::ConfigParamCache;
use betterlite_server_ops::config_param_cache::store::ConfigParamCacheInvalidator;
use serde::Deserialize as _;
use tokio::time::timeout;

use super::config::{FileEndpoints, file_endpoints};
use super::writes::{Snapshot, Writer};
use crate::audit_events::enums::{AuditAction, AuditTable};
use crate::config_audit::{ConfigChange, config_audit_log};
use crate::config_fields::error::ConfigFieldError;
use crate::config_fields::ports::ConfigFieldCaller;
use crate::config_fields::records::GENERAL_SETTINGS;
use crate::config_fields::rows::RedisParamChangePublisher;
use crate::endpoints::passthrough_config_reads::caller::CallerAccess;
use crate::endpoints::passthrough_config_reads::db_read::PASS_THROUGH_FIELD;
use crate::endpoints::passthrough_config_reads::ports::{GeneralSettingsReader, SettingsReadError};
// ast-grep-ignore: no-long-names - B8520 names the shared installer
use crate::endpoints::passthrough_config_writes::initialize::initialize_pass_through_endpoints_in_db as initialize;
use crate::passthrough::route_registration::SharedPassThroughRoutes;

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
    invalidate(writer).await;
    let shared = &writer.state.shared;
    let env = &shared.environment;
    let sync = &shared.config_sync;
    let files = FileEndpoints {
        entries: file_endpoints(&shared.proxy_config),
    };
    let staged = SharedPassThroughRoutes::default();
    initialize(snapshot, &staged, &files, &shared.secrets, env)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the committed pass-through routes could not be installed");
            ConfigFieldError::Internal
        })?;
    let visible = beside_file(&snapshot.endpoints, &files)?;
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
    swap(&mut next.registry.root_path, &mut routes.registry.root_path);
    swap(&mut *routes, &mut *next);
    writer.applied.store(snapshot.version, Ordering::Release);
    Ok(())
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
    let identity = caller.audit_identity();
    let insert = async move {
        let change = ConfigChange {
            param: GENERAL_SETTINGS,
            action: AuditAction::Updated,
            table: AuditTable::Config,
            before: Some(&before),
            after: Some(&after),
            caller: &identity,
        };
        if timeout(AUDIT_WAIT, config_audit_log(&sink, change))
            .await
            .is_err()
        {
            tracing::error!("Failed Creating audit log: the insert timed out");
        }
        drop(slot);
    };
    drop(writer.tasks.spawn(insert));
}

async fn invalidate(writer: &Writer) {
    let sync = &writer.state.shared.config_sync;
    let cache = ConfigParamCache {
        cache: sync.config_cache.as_ref(),
        ttl_seconds: sync.config_ttl_seconds,
    };
    let publisher = RedisParamChangePublisher {
        cache: writer.state.shared.redis.usage.clone(),
    };
    let invalidator = ConfigParamCacheInvalidator {
        cache: &cache,
        publisher: &publisher,
    };
    invalidator.invalidate_param(GENERAL_SETTINGS).await;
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

fn beside_file(stored: &JsonValue, files: &FileEndpoints) -> Result<JsonValue, ConfigFieldError> {
    let mut visible = stored.as_array().cloned().unwrap_or_default();
    let count = visible.len();
    for file in &files.entries {
        let item = serde_json::to_value(file).map_err(|_invalid| ConfigFieldError::Internal)?;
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
