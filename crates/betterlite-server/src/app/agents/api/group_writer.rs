pub(crate) mod database;

use std::error::Error as StdError;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::includes::{
    ConfigMap, IncludeError, MAX_CONFIG_BYTES, read_config, resolve_includes,
};
use betterlite_config::sections::settings::settings_store::Resolution;
use betterlite_config::sections::settings::{DbRow, JsonValue, Section, SettingsStore};
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    GroupAppend, PortFailure, PublicGroupConfigWriter, PublicGroupStore,
};
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_ops::config_fields::error::ConfigFieldError;
use betterlite_server_ops::config_fields::ports::{
    ConfigFieldDatabase, ConfigFieldRowError, object_entries,
};
use betterlite_server_ops::config_overlay_port::ConfigOverlayPortError;
use betterlite_server_ops::signup_defaults_routes::state::SettingsSource as _;
use thiserror::Error;
use tokio::sync::{AcquireError, TryAcquireError};
use tokio::task::JoinError;
use tokio::time::error::Elapsed;
use tokio::time::timeout;

use super::config_file::{LOCK_WAIT, LockedConfig, write_config};
use crate::state::shared::Shared;

const PUBLIC_AGENT_GROUPS: &str = "public_agent_groups";
const SECTION: Section = Section::LitellmSettings;

#[derive(Debug, Error)]
pub enum GroupWriteError {
    #[error(transparent)]
    Save(#[from] ConfigStateError),
    #[error("litellm_settings is not a mapping: {0}")]
    Settings(#[from] ConfigFieldError),
    #[error(transparent)]
    Row(#[from] ConfigFieldRowError),
    #[error("the config file could not be read: {0}")]
    Read(#[from] IncludeError),
    #[error("the configuration could not be reloaded: {0}")]
    Reload(#[from] ConfigOverlayPortError),
    #[error("the config file would be {size} bytes, over the {limit} byte limit", limit = MAX_CONFIG_BYTES)]
    TooLarge { size: u64 },
    #[error("public_agent_groups is not a list of strings: {0}")]
    Groups(#[from] serde_json::Error),
    #[error("agent is already public")]
    Duplicate,
    #[error("the public agent group queue is full")]
    Busy(#[from] TryAcquireError),
    #[error("the public agent group queue is closed")]
    Closed(#[from] AcquireError),
    #[error("timed out waiting for the settings database")]
    PoolTimeout(#[from] Elapsed),
    #[error("the public agent group save stopped")]
    Stopped(#[from] JoinError),
}

#[derive(Clone)]
pub(crate) struct SettingsGroupWriter {
    pub(crate) shared: Arc<Shared>,
    pub(crate) order: Arc<database::CommitOrder>,
}

type Saved = Result<Vec<String>, GroupWriteError>;

pub(super) struct Publication {
    pub(super) append: Option<GroupAppend>,
    pub(super) groups: Vec<String>,
    pub(super) running: Arc<dyn PublicGroupStore>,
}

#[async_trait]
impl PublicGroupConfigWriter for SettingsGroupWriter {
    async fn append_public_group(
        &self,
        append: GroupAppend,
        groups: Arc<dyn PublicGroupStore>,
    ) -> Result<Option<Vec<String>>, PortFailure> {
        match submit(self, Some(append), Vec::new(), groups).await {
            Err(GroupWriteError::Duplicate) => Ok(None),
            Ok(saved) => Ok(Some(saved)),
            Err(error) => Err(PortFailure::from(error)),
        }
    }

    async fn save_public_groups(
        &self,
        groups: Vec<String>,
        running: Arc<dyn PublicGroupStore>,
    ) -> Result<Vec<String>, PortFailure> {
        Ok(submit(self, None, groups, running).await?)
    }
}

async fn submit(
    writer: &SettingsGroupWriter,
    append: Option<GroupAppend>,
    groups: Vec<String>,
    running: Arc<dyn PublicGroupStore>,
) -> Saved {
    let slot = Arc::clone(&writer.order.slots).try_acquire_owned()?;
    let turn = Arc::clone(&writer.order.turn).acquire_owned().await?;
    let store = &writer.shared.general_settings;
    let loaded = store.overlay.reload_config().await?;
    let staged = store.state.config.settings_snapshot().await;
    let publication = Publication {
        append,
        groups,
        running,
    };
    // The request owns the waits before the spawn. Persistence, refresh read included, keeps its slot until the task finishes.
    let task = if let Some(backing) = store.state.database.clone()
        && staged.store_model_in_db_enabled()
    {
        let saver = writer.clone();
        writer.shared.http.tracker.spawn(async move {
            let _slot = slot;
            let view = publication
                .refreshed_groups(&loaded.values, &staged.litellm_settings, &backing)
                .await?;
            saver.save_database(publication, staged, view, turn).await
        })
    } else {
        let file = LockedConfig::open(staged.config_file_path, LOCK_WAIT).await?;
        writer.shared.http.tracker.spawn(async move {
            let _permits = (slot, turn);
            file.edit(move |path| {
                publication.save_file(path, resolve_includes(read_config(path)?, path)?)
            })
            .await
        })
    };
    task.await?
}

impl Publication {
    async fn refreshed_groups(
        &self,
        loaded: &ConfigMap,
        store: &SettingsStore,
        backing: &ConfigFieldDatabase,
    ) -> Result<Option<Vec<String>>, GroupWriteError> {
        let settings = object_entries(loaded.get(SECTION.name()))?;
        let listed = listed_groups(settings.get(PUBLIC_AGENT_GROUPS))?;
        let (Some(_), Some(groups)) = (&self.append, listed) else {
            return Ok(None);
        };
        let present = match store.resolution(PUBLIC_AGENT_GROUPS) {
            Resolution::Db(_) => true,
            Resolution::Config(_) | Resolution::Unset => {
                // Resolution hides stored nulls, but a present key still refreshes the effective list.
                let read = backing.rows.config_param(SECTION.name());
                let row = timeout(database::POOL_WAIT, read).await??;
                row.is_some_and(|values| values.get(PUBLIC_AGENT_GROUPS).is_some())
            }
        };
        Ok(present.then_some(groups))
    }

    fn merge(&mut self, current: Option<Vec<String>>) -> Result<(), GroupWriteError> {
        if let Some(adding) = self.append.take() {
            self.groups = current
                .or_else(|| self.running.groups())
                .unwrap_or_default();
            if !adding.append_to(&mut self.groups) {
                return Err(GroupWriteError::Duplicate);
            }
        }
        Ok(())
    }

    pub(super) fn save_file(mut self, path: &Path, mut values: ConfigMap) -> Saved {
        let mut settings = object_entries(values.get(SECTION.name()))?;
        let bulk = self.append.is_none();
        self.merge(listed_groups(settings.get(PUBLIC_AGENT_GROUPS))?)?;
        if bulk {
            self.running.set_groups(self.groups.clone());
        }
        settings.insert(
            PUBLIC_AGENT_GROUPS.to_owned(),
            JsonValue::from(self.groups.as_slice()),
        );
        values.insert(
            SECTION.name().to_owned(),
            JsonValue::Object(settings.into_iter().collect()),
        );
        write_config(path, &checked_yaml(&values)?)?;
        if !bulk {
            self.running.set_groups(self.groups.clone());
        }
        Ok(self.groups)
    }
}

fn listed_groups(value: Option<&JsonValue>) -> Result<Option<Vec<String>>, GroupWriteError> {
    match value {
        None | Some(JsonValue::Null) => Ok(None),
        Some(listed) => Ok(Some(serde_json::from_value(listed.clone())?)),
    }
}

fn stored_row(settings: &SettingsStore) -> ConfigMap {
    // Strip overlays on a copy so YAML and runtime values never become stored settings.
    let mut stored = settings.clone();
    stored.load_yaml(ConfigMap::new());
    stored.resolved()
}

pub(super) fn settle_groups(
    live: &mut SettingsStore,
    before: &SettingsStore,
    saved: SettingsStore,
) {
    if *live == *before {
        *live = saved;
        return;
    }
    if let Resolution::Db(value) = saved.resolution(PUBLIC_AGENT_GROUPS) {
        let mut row = stored_row(live);
        row.insert(PUBLIC_AGENT_GROUPS.to_owned(), value.clone());
        live.apply_db_row(DbRow::LitellmSettings, row);
    }
}

pub(super) fn checked_yaml(values: &ConfigMap) -> Result<String, GroupWriteError> {
    let yaml = serde_saphyr::to_string(values)
        .map_err(|source| ConfigStateError::SerializeConfig { source })?;
    let size = u64::try_from(yaml.len()).unwrap_or(u64::MAX);
    if size > MAX_CONFIG_BYTES {
        return Err(GroupWriteError::TooLarge { size });
    }
    Ok(yaml)
}

// The route downcasts ConfigOwned to preserve its structured 400 response.
impl From<GroupWriteError> for PortFailure {
    fn from(error: GroupWriteError) -> Self {
        let source: Box<dyn StdError + Send + Sync> = match error {
            GroupWriteError::Save(saved) => Box::new(saved),
            other @ (GroupWriteError::Settings(_)
            | GroupWriteError::Row(_)
            | GroupWriteError::Read(_)
            | GroupWriteError::Reload(_)
            | GroupWriteError::TooLarge { .. }
            | GroupWriteError::Groups(_)
            | GroupWriteError::Duplicate
            | GroupWriteError::Busy(_)
            | GroupWriteError::Closed(_)
            | GroupWriteError::PoolTimeout(_)
            | GroupWriteError::Stopped(_)) => Box::new(other),
        };
        Self { source }
    }
}
