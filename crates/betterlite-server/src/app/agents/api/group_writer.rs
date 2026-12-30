use std::error::Error as StdError;
use std::iter;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::includes::{
    ConfigMap, IncludeError, MAX_CONFIG_BYTES, read_config, resolve_includes,
};
use betterlite_config::sections::settings::settings_store::Resolution;
use betterlite_config::sections::settings::{
    ConfigOwnedKeyError, JsonValue, Section, SettingsStore,
};
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    GroupAppend, PortFailure, PublicGroupConfigWriter, PublicGroupStore,
};
use betterlite_server_mcp::proxy_config_state::database::ConfigStateDatabase;
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::save::save_config;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_fields::error::ConfigFieldError;
use betterlite_server_ops::config_fields::ports::object_entries;
use betterlite_server_ops::config_overlay_port::ConfigOverlayPortError;
use betterlite_server_ops::signup_defaults_routes::state::SettingsSource as _;
use thiserror::Error;
use tokio::sync::Mutex;

use super::config_file::{FileEdit, LOCK_WAIT, edit_config_file};
use crate::state::auth_request_policy::LivePolicy;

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
    #[error(transparent)]
    Owned(#[from] ConfigOwnedKeyError),
}

// proxy_config.get_config and save_config for public_agent_groups, through the live config the settings routes save
pub struct SettingsGroupWriter {
    pub policy: Arc<LivePolicy>,
    // every make_public on this proxy runs its reload, check and save in turn, so two appends both land
    pub turns: Arc<Mutex<()>>,
}

impl SettingsGroupWriter {
    async fn write(&self, groups: &[String]) -> Result<(), GroupWriteError> {
        let _turn = self.turns.lock().await;
        let store = &self.policy.store;
        let Some(database) = store.state.database.as_ref() else {
            return self.write_file(groups).await;
        };
        // get_config reloads first, so YAML ownership and a store_model_in_db set since startup decide the save
        let loaded = store.overlay.reload_config().await?;
        let staged = store.state.config.settings_snapshot().await;
        if !staged.store_model_in_db_enabled() {
            return self.write_file(groups).await;
        }
        self.save_database(database.store.as_ref(), loaded, staged, groups)
            .await
    }

    // make_agent_public: get_config, then the duplicate check and the append against the list this save writes
    async fn append(
        &self,
        append: &GroupAppend,
        groups: &dyn PublicGroupStore,
    ) -> Result<Option<Vec<String>>, GroupWriteError> {
        let _turn = self.turns.lock().await;
        let store = &self.policy.store;
        let Some(database) = store.state.database.as_ref() else {
            return self.append_to_file(append, groups).await;
        };
        let loaded = store.overlay.reload_config().await?;
        let staged = store.state.config.settings_snapshot().await;
        if let Some(listed) = database_groups(&staged.litellm_settings)? {
            groups.set_groups(listed);
        }
        if !staged.store_model_in_db_enabled() {
            return self.append_to_file(append, groups).await;
        }
        let Some(updated) = append.appended(groups.groups().unwrap_or_default()) else {
            return Ok(None);
        };
        self.save_database(database.store.as_ref(), loaded, staged, &updated)
            .await?;
        groups.set_groups(updated.clone());
        Ok(Some(updated))
    }

    async fn save_database(
        &self,
        database: &dyn ConfigStateDatabase,
        loaded: ConfigWithBaseline,
        mut staged: ProxyConfigState,
        groups: &[String],
    ) -> Result<(), GroupWriteError> {
        let before = staged.litellm_settings.clone();
        let mut saved = database_edit(loaded, groups)?;
        save_config(&mut staged, &mut saved, false, Some(database)).await?;
        let mut live = self.policy.store.state.config.lock().await;
        settle_groups(
            &mut live.litellm_settings,
            &before,
            staged.litellm_settings,
            groups,
        )?;
        live.snapshot = with_groups(live.snapshot(), groups)?;
        Ok(())
    }

    // the file as written, so os.environ references stay unresolved: docs/deviations/B8647.yaml
    async fn write_file(&self, groups: &[String]) -> Result<(), GroupWriteError> {
        let root = self
            .policy
            .store
            .state
            .config
            .lock()
            .await
            .config_file_path
            .clone();
        let listed = groups.to_vec();
        edit_config_file::<GroupWriteError, _, _>(root, LOCK_WAIT, move |path| {
            let file = resolve_includes(read_config(path)?, path)?;
            let yaml = checked_yaml(&with_groups(file, &listed)?)?;
            Ok(FileEdit {
                yaml: Some(yaml),
                outcome: (),
            })
        })
        .await
    }

    // the list the file holds once its lock is held, or the running one when the file sets none
    async fn append_to_file(
        &self,
        append: &GroupAppend,
        groups: &dyn PublicGroupStore,
    ) -> Result<Option<Vec<String>>, GroupWriteError> {
        let root = self
            .policy
            .store
            .state
            .config
            .lock()
            .await
            .config_file_path
            .clone();
        let running = groups.groups().unwrap_or_default();
        let adding = append.clone();
        let appended = edit_config_file::<GroupWriteError, _, _>(root, LOCK_WAIT, move |path| {
            let file = resolve_includes(read_config(path)?, path)?;
            let current = listed_groups(&file)?.unwrap_or(running);
            let Some(listed) = adding.appended(current) else {
                return Ok(FileEdit {
                    yaml: None,
                    outcome: None,
                });
            };
            let yaml = checked_yaml(&with_groups(file, &listed)?)?;
            Ok(FileEdit {
                yaml: Some(yaml),
                outcome: Some(listed),
            })
        })
        .await?;
        if let Some(listed) = &appended {
            groups.set_groups(listed.clone());
        }
        Ok(appended)
    }
}

// _apply_litellm_settings_db_values sets litellm.public_agent_groups only when the database row supplies the key
fn database_groups(settings: &SettingsStore) -> Result<Option<Vec<String>>, GroupWriteError> {
    if !matches!(settings.resolution(PUBLIC_AGENT_GROUPS), Resolution::Db(_)) {
        return Ok(None);
    }
    let listed = settings.get(PUBLIC_AGENT_GROUPS).cloned();
    Ok(listed.map(serde_json::from_value).transpose()?)
}

fn listed_groups(values: &ConfigMap) -> Result<Option<Vec<String>>, GroupWriteError> {
    let settings = object_entries(values.get(Section::LitellmSettings.name()))?;
    match settings.get(PUBLIC_AGENT_GROUPS) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(listed) => Ok(Some(serde_json::from_value(listed.clone())?)),
    }
}

// an untouched live store takes the saved one; one another save changed meanwhile keeps its keys and gets this list
pub(super) fn settle_groups(
    live: &mut SettingsStore,
    before: &SettingsStore,
    saved: SettingsStore,
    groups: &[String],
) -> Result<(), GroupWriteError> {
    if *live == *before {
        *live = saved;
        return Ok(());
    }
    let listed = groups.iter().cloned().map(JsonValue::String).collect();
    Ok(live.insert(PUBLIC_AGENT_GROUPS, JsonValue::Array(listed))?)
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

#[async_trait]
impl PublicGroupConfigWriter for SettingsGroupWriter {
    async fn append_public_group(
        &self,
        append: &GroupAppend,
        groups: &dyn PublicGroupStore,
    ) -> Result<Option<Vec<String>>, PortFailure> {
        self.append(append, groups).await.map_err(port_failure)
    }

    async fn save_public_groups(&self, groups: &[String]) -> Result<(), PortFailure> {
        self.write(groups).await.map_err(port_failure)
    }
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
        | GroupWriteError::Owned(_)) => Box::new(other),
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
