mod database;
pub(crate) mod worker;

use std::error::Error as StdError;
use std::iter;
use std::path::PathBuf;
use std::sync::Arc;

use betterlite_config::sections::includes::{
    ConfigMap, IncludeError, MAX_CONFIG_BYTES, read_config, resolve_includes,
};
use betterlite_config::sections::settings::settings_store::Resolution;
use betterlite_config::sections::settings::{DbRow, JsonValue, Section, SettingsStore};
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    GroupAppend, PortFailure, PublicGroupStore,
};
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_fields::error::ConfigFieldError;
use betterlite_server_ops::config_fields::ports::object_entries;
use betterlite_server_ops::config_overlay_port::ConfigOverlayPortError;
use betterlite_server_ops::signup_defaults_routes::state::SettingsSource as _;
use thiserror::Error;
use tokio::sync::oneshot::error::RecvError;

use super::config_file::{FileEdit, LOCK_WAIT, edit_config_file};
use crate::state::shared::Shared;

const PUBLIC_AGENT_GROUPS: &str = "public_agent_groups";

// why a public_agent_groups save failed
#[derive(Debug, Error)]
pub enum GroupWriteError {
    #[error(transparent)]
    Save(#[from] ConfigStateError),
    #[error("litellm_settings is not a mapping: {0}")]
    Settings(#[from] ConfigFieldError),
    #[error("the config file could not be read: {0}")]
    Read(#[from] IncludeError),
    #[error("the configuration could not be reloaded: {0}")]
    Reload(#[from] ConfigOverlayPortError),
    #[error("the config file would be {size} bytes, over the {limit} byte limit", limit = MAX_CONFIG_BYTES)]
    TooLarge { size: u64 },
    #[error("public_agent_groups is not a list of strings: {0}")]
    Groups(#[from] serde_json::Error),
    #[error("the settings row changed on every publication attempt")]
    Conflict,
    #[error("the public agent group queue is full")]
    Busy,
    #[error("the public agent group worker stopped")]
    Stopped(#[from] RecvError),
}

pub(crate) struct SettingsGroupWriter {
    pub(crate) shared: Arc<Shared>,
    pub(crate) pending: Arc<worker::Queue>,
}

enum Edit {
    Replace(Vec<String>),
    Append(GroupAppend),
}

async fn publish(
    shared: &Shared,
    edit: Edit,
    running: &dyn PublicGroupStore,
) -> Result<Option<Vec<String>>, GroupWriteError> {
    // Bulk replacement is visible even on save failure, but only once its turn starts.
    if let Edit::Replace(list) = &edit {
        running.set_groups(list.clone());
        return persist(shared, edit, running).await;
    }
    let appended = persist(shared, edit, running).await?;
    if let Some(list) = &appended {
        running.set_groups(list.clone());
    }
    Ok(appended)
}

async fn persist(
    shared: &Shared,
    edit: Edit,
    running: &dyn PublicGroupStore,
) -> Result<Option<Vec<String>>, GroupWriteError> {
    let store = &shared.general_settings;
    let Some(backing) = store.state.database.as_ref() else {
        let path = store.state.config.lock().await.config_file_path.clone();
        return save_file(path, edit, running).await;
    };
    let loaded = store.overlay.reload_config().await?;
    let mut staged = store.state.config.settings_snapshot().await;
    if !staged.store_model_in_db_enabled() {
        let settings = &staged.litellm_settings;
        if matches!(edit, Edit::Append(_)) && stored_row(settings).contains_key(PUBLIC_AGENT_GROUPS)
        {
            refresh_groups(settings, running)?;
        }
        return save_file(staged.config_file_path, edit, running).await;
    }
    let before = staged.litellm_settings.clone();
    let groups = match edit {
        Edit::Replace(list) => {
            database::replace(&mut staged, loaded, &list, backing.store.as_ref()).await?;
            list
        }
        Edit::Append(adding) => {
            let Some(list) = append_database(shared, &mut staged, &adding, running).await? else {
                return Ok(None);
            };
            list
        }
    };
    let mut live = store.state.config.lock().await;
    settle_groups(&mut live.litellm_settings, &before, staged.litellm_settings);
    live.snapshot = with_groups(live.snapshot(), &groups)?;
    Ok(Some(groups))
}

async fn append_database(
    shared: &Shared,
    staged: &mut ProxyConfigState,
    adding: &GroupAppend,
    running: &dyn PublicGroupStore,
) -> Result<Option<Vec<String>>, GroupWriteError> {
    let store = shared
        .db
        .as_deref()
        .ok_or(ConfigOverlayPortError::DatabaseUnavailable)?;
    let mut client = store
        .session()
        .await
        .map_err(|source| ConfigStateError::Database { source })?;
    let result = database::append(&mut client, staged, adding, running).await?;
    drop(client);
    if result.is_some()
        && matches!(
            staged.litellm_settings.resolution(PUBLIC_AGENT_GROUPS),
            Resolution::Db(_)
        )
    {
        database::invalidate(shared).await;
    }
    Ok(result)
}

async fn save_file(
    path: PathBuf,
    edit: Edit,
    groups: &dyn PublicGroupStore,
) -> Result<Option<Vec<String>>, GroupWriteError> {
    let running = match &edit {
        Edit::Append(_) => groups.groups().unwrap_or_default(),
        Edit::Replace(_) => Vec::new(),
    };
    edit_config_file::<GroupWriteError, _, _>(path, LOCK_WAIT, move |root| {
        let file = resolve_includes(read_config(root)?, root)?;
        let listed = match edit {
            Edit::Replace(list) => list,
            Edit::Append(adding) => {
                let current = listed_groups(&file)?.unwrap_or(running);
                let Some(updated) = adding.appended(current) else {
                    return Ok(FileEdit {
                        yaml: None,
                        outcome: None,
                    });
                };
                updated
            }
        };
        let yaml = checked_yaml(&with_groups(file, &listed)?)?;
        Ok(FileEdit {
            yaml: Some(yaml),
            outcome: Some(listed),
        })
    })
    .await
}

fn listed_groups(values: &ConfigMap) -> Result<Option<Vec<String>>, GroupWriteError> {
    let settings = object_entries(values.get(Section::LitellmSettings.name()))?;
    match settings.get(PUBLIC_AGENT_GROUPS) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(listed) => Ok(Some(serde_json::from_value(listed.clone())?)),
    }
}

fn refresh_groups(
    settings: &SettingsStore,
    running: &dyn PublicGroupStore,
) -> Result<(), GroupWriteError> {
    if let Some(value) = settings
        .get(PUBLIC_AGENT_GROUPS)
        .filter(|value| !value.is_null())
    {
        running.set_groups(serde_json::from_value(value.clone())?);
    }
    Ok(())
}

fn stored_row(settings: &SettingsStore) -> ConfigMap {
    // Strip overlays on a copy so YAML and runtime values never become stored settings.
    let mut stored = settings.clone();
    stored.load_yaml(ConfigMap::new());
    stored.resolved()
}

// Only replay this publication's key if another settings save committed during I/O.
pub(super) fn settle_groups(
    live: &mut SettingsStore,
    before: &SettingsStore,
    saved: SettingsStore,
) {
    if *live == *before {
        *live = saved;
    } else if let Resolution::Db(value) = saved.resolution(PUBLIC_AGENT_GROUPS) {
        let mut row = stored_row(live);
        row.insert(PUBLIC_AGENT_GROUPS.to_owned(), value.clone());
        live.apply_db_row(DbRow::LitellmSettings, row);
    }
}

// the reloaded config with the new list, diffed against what the reload read so a settings save in between survives
pub(super) fn database_edit(
    loaded: ConfigWithBaseline,
    groups: &[String],
) -> Result<ConfigWithBaseline, GroupWriteError> {
    let ConfigWithBaseline { values, baseline } = loaded;
    let unchanged = mapped_sections(baseline.unwrap_or_else(|| values.clone()));
    Ok(ConfigWithBaseline::with_baseline(
        with_groups(mapped_sections(values), groups)?,
        unchanged,
    ))
}

// LiteLLM reads a null settings section as an empty mapping, and the database saver accepts only a mapping
fn mapped_sections(mut values: ConfigMap) -> ConfigMap {
    for section in [
        Section::GeneralSettings,
        Section::LitellmSettings,
        Section::RouterSettings,
    ] {
        if values.get(section.name()) == Some(&JsonValue::Null) {
            let empty = iter::empty::<(String, JsonValue)>().collect();
            values.insert(section.name().to_owned(), JsonValue::Object(empty));
        }
    }
    values
}

// the gateway refuses to start from a file over MAX_CONFIG_BYTES, so a save never writes one
pub(super) fn checked_yaml(values: &ConfigMap) -> Result<String, GroupWriteError> {
    let yaml = serde_saphyr::to_string(values)
        .map_err(|source| ConfigStateError::SerializeConfig { source })?;
    let size = u64::try_from(yaml.len()).unwrap_or(u64::MAX);
    if size > MAX_CONFIG_BYTES {
        return Err(GroupWriteError::TooLarge { size });
    }
    Ok(yaml)
}

// a save error stays the ConfigStateError itself, so the route can find ConfigOwned by downcasting
fn port_failure(error: GroupWriteError) -> PortFailure {
    let source: Box<dyn StdError + Send + Sync> = match error {
        GroupWriteError::Save(saved) => Box::new(saved),
        other @ (GroupWriteError::Settings(_)
        | GroupWriteError::Read(_)
        | GroupWriteError::Reload(_)
        | GroupWriteError::TooLarge { .. }
        | GroupWriteError::Groups(_)
        | GroupWriteError::Busy
        | GroupWriteError::Conflict
        | GroupWriteError::Stopped(_)) => Box::new(other),
    };
    PortFailure { source }
}

fn with_groups(mut values: ConfigMap, groups: &[String]) -> Result<ConfigMap, GroupWriteError> {
    let section = Section::LitellmSettings.name();
    let mut settings = object_entries(values.get(section))?;
    let listed = groups.iter().cloned().map(JsonValue::String).collect();
    settings.insert(PUBLIC_AGENT_GROUPS.to_owned(), JsonValue::Array(listed));
    values.insert(
        section.to_owned(),
        JsonValue::Object(settings.into_iter().collect()),
    );
    Ok(values)
}
