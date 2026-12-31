use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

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
use deadpool_postgres::Client;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;
use tokio_postgres::Error as PostgresError;

use super::{
    GroupWriteError, PUBLIC_AGENT_GROUPS, Publication, SECTION, Saved, SettingsGroupWriter,
    listed_groups, settle_groups,
};
use crate::state::shared::Shared;

pub(super) const POOL_WAIT: Duration = Duration::from_secs(5);
// Leave time for PostgreSQL to report its shorter lock and statement deadlines.
const TRANSACTION_WAIT: Duration = Duration::from_secs(6);

// Both pg_settings values use milliseconds, with zero meaning unlimited.
const DEADLINES: &str =
    "SELECT set_config(name, LEAST(NULLIF(setting::integer, 0), 5000)::text, true)
    FROM pg_settings WHERE name IN ('statement_timeout', 'lock_timeout')";

pub(crate) struct CommitOrder {
    pub(super) slots: Arc<Semaphore>,
    pub(super) turn: Arc<Semaphore>,
    next: AtomicU64,
    installed: AtomicU64,
    // A failed bulk save changes only the running list, never the committed snapshot.
    visible: AtomicU64,
}

impl Default for CommitOrder {
    fn default() -> Self {
        Self::with_queue_limit(32)
    }
}

impl CommitOrder {
    pub(in super::super) fn with_queue_limit(queued: usize) -> Self {
        // Count the active writer too, so a zero queue still admits one publication.
        let slots = queued.saturating_add(1).min(Semaphore::MAX_PERMITS);
        Self {
            slots: Arc::new(Semaphore::new(slots)),
            turn: Arc::new(Semaphore::new(1)),
            next: AtomicU64::default(),
            installed: AtomicU64::default(),
            visible: AtomicU64::default(),
        }
    }

    pub(in super::super) fn show(
        &self,
        revision: u64,
        publication: &Publication,
        groups: &[String],
    ) {
        if revision >= self.visible.fetch_max(revision, Ordering::Relaxed) {
            publication.running.set_groups(groups.to_vec());
        }
    }

    pub(in super::super) fn install(
        &self,
        revision: u64,
        live: &mut ProxyConfigState,
        publication: &Publication,
        (before, saved): (&SettingsStore, SettingsStore),
    ) {
        if revision >= self.installed.fetch_max(revision, Ordering::Relaxed) {
            settle_groups(&mut live.litellm_settings, before, saved);
            update_snapshot(live, &publication.groups);
        }
    }
}

fn failure(source: PostgresError) -> ConfigStateError {
    ConfigStateError::Database {
        source: backend(source),
    }
}

pub(in super::super) async fn locked_row(
    transaction: &DbSession<'_>,
) -> Result<ConfigMap, ConfigStateError> {
    transaction
        .batch_execute(DEADLINES)
        .await
        .map_err(failure)?;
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
    text.map_or_else(
        || Ok(ConfigMap::new()),
        |stored| decode_section_values(SECTION, &stored),
    )
}

async fn write_row(
    transaction: &DbSession<'_>,
    staged: &mut ProxyConfigState,
    mut row: ConfigMap,
    groups: &[String],
) -> Result<bool, ConfigStateError> {
    let key = PUBLIC_AGENT_GROUPS.to_owned();
    let value = JsonValue::from(groups);
    if matches!(
        staged.litellm_settings.resolution(&key),
        Resolution::Config(_)
    ) {
        staged.reject_config_owned_writes(SECTION, &ConfigMap::from([(key, value)]))?;
        return Ok(false);
    }
    // The locked row is already staged, including any keys changed since the reload.
    if row.get(&key) == Some(&value) {
        return Ok(false);
    }
    row.insert(key, value);
    transaction.write_values(SECTION, &row).await?;
    staged
        .litellm_settings
        .apply_db_row(DbRow::LitellmSettings, row);
    Ok(true)
}

fn locked_groups(
    staged: &mut SettingsStore,
    row: &ConfigMap,
) -> Result<Option<Vec<String>>, GroupWriteError> {
    staged.apply_db_row(DbRow::LitellmSettings, row.clone());
    let Some(stored) = row.get(PUBLIC_AGENT_GROUPS) else {
        return Ok(None);
    };
    match staged.resolution(PUBLIC_AGENT_GROUPS) {
        Resolution::Config(_) => listed_groups(staged.get(PUBLIC_AGENT_GROUPS)),
        Resolution::Db(_) | Resolution::Unset => listed_groups(Some(stored)),
    }
}

async fn connection(shared: &Shared) -> Result<Client, GroupWriteError> {
    let store = shared
        .db
        .as_deref()
        .ok_or(ConfigOverlayPortError::DatabaseUnavailable)?;
    let client = timeout(POOL_WAIT, store.session())
        .await?
        .map_err(|source| ConfigStateError::Database { source })?;
    Ok(client)
}

impl SettingsGroupWriter {
    pub(super) async fn save_database(
        &self,
        mut publication: Publication,
        mut staged: ProxyConfigState,
        refreshed: Option<Vec<String>>,
        turn: OwnedSemaphorePermit,
    ) -> Saved {
        let before = staged.litellm_settings.clone();
        let revision = self.order.next.fetch_add(1, Ordering::Relaxed);
        let bulk = publication.append.is_none();
        let shown = if bulk {
            Some(publication.groups.as_slice())
        } else {
            refreshed.as_deref()
        };
        if let Some(groups) = shown {
            self.order.show(revision, &publication, groups);
        }
        let mut changed = false;
        let view = (revision, refreshed.as_deref());
        let saved = self
            .persist(&mut publication, &mut staged, view, &mut changed)
            .await;
        if saved.is_ok() || matches!(saved, Err(GroupWriteError::Duplicate)) {
            let row = (&before, staged.litellm_settings);
            let mut live = self.shared.general_settings.state.config.lock().await;
            self.order.install(revision, &mut live, &publication, row);
            if !bulk && saved.is_ok() {
                self.order.show(revision, &publication, &publication.groups);
            }
        }
        drop(turn);
        // A lost COMMIT reply may hide a successful write. Evict without publishing it.
        if changed {
            invalidate(&self.shared).await;
        }
        saved?;
        Ok(publication.groups)
    }

    async fn persist(
        &self,
        publication: &mut Publication,
        staged: &mut ProxyConfigState,
        (revision, refreshed): (u64, Option<&[String]>),
        changed: &mut bool,
    ) -> Result<(), GroupWriteError> {
        let mut client = connection(&self.shared).await?;
        let save = async {
            let transaction = client.transaction().await.map_err(failure)?;
            let row = locked_row(&transaction).await?;
            let current = locked_groups(&mut staged.litellm_settings, &row)?;
            if publication.append.is_some()
                && current.as_deref() != refreshed
                && let Some(groups) = &current
            {
                self.order.show(revision, publication, groups);
            }
            let merged = publication.merge(current);
            *changed =
                merged.is_ok() && write_row(&transaction, staged, row, &publication.groups).await?;
            if let Err(source) = transaction.commit().await {
                *changed = *changed && source.as_db_error().is_none();
                return Err(GroupWriteError::Save(failure(source)));
            }
            merged
        };
        match timeout(TRANSACTION_WAIT, save).await {
            Ok(result) => result,
            Err(elapsed) => {
                drop(Client::take(client));
                Err(GroupWriteError::PoolTimeout(elapsed))
            }
        }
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
