use std::sync::atomic::{AtomicU64, Ordering};

use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::settings::settings_store::Resolution;
use betterlite_config::sections::settings::{DbRow, JsonValue, SettingsStore};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_db::table_ops::ConfigParamInvalidator as _;
use betterlite_server_mcp::proxy_config_state::database::ConfigSectionTransaction as _;
use betterlite_server_mcp::proxy_config_state::database::postgres::{
    READ_CONFIG_SQL, decode_section_values,
};
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_fields::rows::RedisParamChangePublisher;
use betterlite_server_ops::config_overlay_port::ConfigOverlayPortError;
use betterlite_server_ops::config_param_cache::ConfigParamCache;
use betterlite_server_ops::config_param_cache::store::ConfigParamCacheInvalidator;
use tokio_postgres::Error as PostgresError;

use super::{
    GroupWriteError, PUBLIC_AGENT_GROUPS, Publication, SECTION, Saved, SettingsGroupWriter,
    listed_groups, settle_groups,
};
use crate::state::shared::Shared;

// PostgreSQL releases its lock before the committing task necessarily resumes.
#[derive(Default)]
pub(crate) struct CommitOrder {
    next: AtomicU64,
    installed: AtomicU64,
    // A failed bulk save changes only the running list, never the committed snapshot.
    visible: AtomicU64,
}

impl CommitOrder {
    pub(in super::super) fn install(
        &self,
        revision: u64,
        live: &mut ProxyConfigState,
        publication: &Publication,
        committed: Option<(&SettingsStore, SettingsStore)>,
    ) {
        if let Some((before, saved)) = committed
            && revision >= self.installed.fetch_max(revision, Ordering::Relaxed)
        {
            settle_groups(&mut live.litellm_settings, before, saved);
            update_snapshot(live, &publication.groups);
        }
        if revision >= self.visible.fetch_max(revision, Ordering::Relaxed) {
            publication.running.set_groups(publication.groups.clone());
        }
    }
}

fn failure(source: PostgresError) -> ConfigStateError {
    ConfigStateError::Database {
        source: backend(source),
    }
}

async fn locked_row(transaction: &DbSession<'_>) -> Result<ConfigMap, ConfigStateError> {
    // MCP uses the same section lock, which also serializes creation of a missing row.
    transaction.lock_section(SECTION).await?;
    let sql = format!("{READ_CONFIG_SQL} FOR UPDATE");
    let found = transaction
        .query_opt(&sql, &[&SECTION.name()])
        .await
        .map_err(failure)?;
    let Some(row) = found else {
        return Ok(ConfigMap::new());
    };
    let text: Option<String> = row.try_get(0).map_err(failure)?;
    match text {
        Some(stored) => decode_section_values(SECTION, &stored),
        None => Ok(ConfigMap::new()),
    }
}

async fn write_row(
    transaction: &DbSession<'_>,
    staged: &mut ProxyConfigState,
    mut row: ConfigMap,
    groups: &[String],
) -> Result<(), ConfigStateError> {
    let key = PUBLIC_AGENT_GROUPS.to_owned();
    let value = JsonValue::from(groups);
    if matches!(
        staged.litellm_settings.resolution(&key),
        Resolution::Config(_)
    ) {
        return staged.reject_config_owned_writes(SECTION, &ConfigMap::from([(key, value)]));
    }
    row.insert(key, value);
    transaction.write_values(SECTION, &row).await?;
    staged
        .litellm_settings
        .apply_db_row(DbRow::LitellmSettings, row);
    Ok(())
}

impl SettingsGroupWriter {
    pub(super) async fn save_database(
        &self,
        mut publication: Publication,
        mut staged: ProxyConfigState,
    ) -> Saved {
        let before = staged.litellm_settings.clone();
        let bulk = publication.append.is_none();
        // Failures before lock acquisition have no transaction order.
        let mut revision = self.order.next.fetch_add(1, Ordering::Relaxed);
        let saved = self
            .persist(&mut publication, &mut staged, &mut revision)
            .await;
        let committed = saved.is_ok() || matches!(saved, Err(GroupWriteError::Duplicate));
        if saved.is_ok()
            && matches!(
                staged.litellm_settings.resolution(PUBLIC_AGENT_GROUPS),
                Resolution::Db(_)
            )
        {
            invalidate(&self.shared).await;
        }
        if committed || bulk {
            let row = committed.then_some((&before, staged.litellm_settings));
            let mut live = self.shared.general_settings.state.config.lock().await;
            self.order.install(revision, &mut live, &publication, row);
        }
        saved?;
        Ok(publication.groups)
    }

    async fn persist(
        &self,
        publication: &mut Publication,
        staged: &mut ProxyConfigState,
        revision: &mut u64,
    ) -> Result<(), GroupWriteError> {
        let store = self
            .shared
            .db
            .as_deref()
            .ok_or(ConfigOverlayPortError::DatabaseUnavailable)?;
        let mut client = store
            .session()
            .await
            .map_err(|source| ConfigStateError::Database { source })?;
        let transaction = client.transaction().await.map_err(failure)?;
        let row = locked_row(&transaction).await?;
        *revision = self.order.next.fetch_add(1, Ordering::Relaxed);
        staged
            .litellm_settings
            .apply_db_row(DbRow::LitellmSettings, row.clone());
        let current = match row.get(PUBLIC_AGENT_GROUPS) {
            None => None,
            Some(stored) => match staged.litellm_settings.resolution(PUBLIC_AGENT_GROUPS) {
                Resolution::Config(_) => {
                    listed_groups(staged.litellm_settings.get(PUBLIC_AGENT_GROUPS))?
                }
                Resolution::Db(_) | Resolution::Unset => listed_groups(Some(stored))?,
            },
        };
        let merged = publication.merge(current);
        if merged.is_ok() {
            write_row(&transaction, staged, row, &publication.groups).await?;
        }
        transaction.commit().await.map_err(failure)?;
        merged
    }
}

fn update_snapshot(live: &mut ProxyConfigState, groups: &[String]) {
    if let Some(JsonValue::Object(settings)) = live.snapshot.get_mut(SECTION.name()) {
        settings.insert(PUBLIC_AGENT_GROUPS.to_owned(), JsonValue::from(groups));
    } else {
        let settings = live.litellm_settings.resolved();
        live.snapshot.insert(
            SECTION.name().to_owned(),
            JsonValue::Object(settings.into_iter().collect()),
        );
    }
}

async fn invalidate(shared: &Shared) {
    let sync = &shared.config_sync;
    let cache = ConfigParamCache {
        cache: sync.config_cache.as_ref(),
        ttl_seconds: sync.config_ttl_seconds,
    };
    let publisher = RedisParamChangePublisher {
        cache: shared.redis.usage.clone(),
    };
    ConfigParamCacheInvalidator {
        cache: &cache,
        publisher: &publisher,
    }
    .invalidate_param(SECTION.name())
    .await;
}
