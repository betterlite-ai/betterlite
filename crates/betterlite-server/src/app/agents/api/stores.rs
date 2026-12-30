use std::error::Error as StdError;
use std::iter;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::agent_store::AgentIdentityStore;
use betterlite_auth::agent_store::agent::load;
use betterlite_auth::identity::{AgentIdentityFailure, FailureCode};
use betterlite_config::sections::includes::{
    ConfigMap, IncludeError, MAX_CONFIG_BYTES, read_config, resolve_includes,
};
use betterlite_config::sections::settings::{JsonValue, Section};
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    AgentRowLookup, KnownAgent, PortFailure, PublicGroupConfigWriter,
};
use betterlite_server_mcp::agent_endpoints::agent_reads::AgentReads as _;
use betterlite_server_mcp::agent_endpoints::agent_reads::postgres::PgAgentReads;
use betterlite_server_mcp::agent_endpoints::identity_admin::routes::IdentityStatusReads;
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::save::save_config;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_ops::config_fields::error::ConfigFieldError;
use betterlite_server_ops::config_fields::ports::object_entries;
use betterlite_server_ops::config_overlay_port::ConfigOverlayPortError;
use betterlite_server_ops::signup_defaults_routes::state::SettingsSource as _;
use thiserror::Error;

use super::config_file::edit_config_file;
use crate::state::auth_request_policy::LivePolicy;

const PUBLIC_AGENT_GROUPS: &str = "public_agent_groups";

// B4781's status reads over B4773's store; LiteLLM builds the store without a database too, and its read then fails
#[derive(Clone)]
pub struct StoreIdentityStatus {
    pub store: Option<AgentIdentityStore>,
}

impl IdentityStatusReads for StoreIdentityStatus {
    async fn agent(&self, agent_id: &str) -> Result<Option<PolicyAgent>, AgentIdentityFailure> {
        let store = self.store.as_ref().ok_or_else(|| AgentIdentityFailure {
            code: FailureCode::PolicyUnavailable,
            message: String::from("Agent policy could not be loaded"),
        })?;
        load(store, agent_id).await
    }
}

// agents_table(prisma_client).find_unique through B4784's read, the kill switch kept typed so Debug never prints its secrets
pub struct DatabaseAgentRows {
    pub reads: Arc<PgAgentReads>,
}

#[async_trait]
impl AgentRowLookup for DatabaseAgentRows {
    async fn agent_row(&self, agent_id: &str) -> Result<Option<KnownAgent>, PortFailure> {
        let found = self
            .reads
            .agent_row(agent_id)
            .await
            .map_err(|error| PortFailure {
                source: Box::new(error),
            })?;
        Ok(found.map(|agent| KnownAgent {
            agent_id: agent.agent_id,
            agent_name: agent.agent_name,
            kill_switch: agent.kill_switch,
        }))
    }
}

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
}

// proxy_config.save_config with litellm_settings.public_agent_groups set, through the live config the settings routes save
pub struct SettingsGroupWriter {
    pub policy: Arc<LivePolicy>,
}

impl SettingsGroupWriter {
    async fn write(&self, groups: &[String]) -> Result<(), GroupWriteError> {
        let store = &self.policy.store;
        let Some(database) = store.state.database.as_ref() else {
            return self.write_file(groups).await;
        };
        // get_config reloads first, so YAML ownership and a store_model_in_db set since startup decide the save
        let loaded = store.overlay.reload_config().await?;
        let mut staged = store.state.config.settings_snapshot().await;
        if !staged.store_model_in_db_enabled() {
            return self.write_file(groups).await;
        }
        let before = staged.litellm_settings.clone();
        let mut saved = database_edit(loaded, groups)?;
        save_config(
            &mut staged,
            &mut saved,
            false,
            Some(database.store.as_ref()),
        )
        .await?;
        let mut live = store.state.config.lock().await;
        if live.litellm_settings == before {
            live.litellm_settings = staged.litellm_settings;
        }
        live.snapshot = with_groups(live.snapshot(), groups)?;
        Ok(())
    }

    // the file as written, so os.environ references stay unresolved: docs/deviations/B8647.yaml
    async fn write_file(&self, groups: &[String]) -> Result<(), GroupWriteError> {
        let live = &self.policy.store.state.config;
        let root = live.lock().await.config_file_path.clone();
        let listed = groups.to_vec();
        edit_config_file(root, move |path| {
            let file = resolve_includes(read_config(path)?, path)?;
            checked_yaml(&with_groups(file, &listed)?)
        })
        .await
    }

    async fn reloaded_groups(&self) -> Result<Option<Vec<String>>, GroupWriteError> {
        let loaded = self.policy.store.overlay.reload_config().await?;
        let settings = object_entries(loaded.values.get(Section::LitellmSettings.name()))?;
        match settings.get(PUBLIC_AGENT_GROUPS) {
            None | Some(JsonValue::Null) => Ok(None),
            Some(listed) => Ok(Some(serde_json::from_value(listed.clone())?)),
        }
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

#[async_trait]
impl PublicGroupConfigWriter for SettingsGroupWriter {
    async fn reload_public_groups(&self) -> Result<Option<Vec<String>>, PortFailure> {
        self.reloaded_groups().await.map_err(port_failure)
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
        | GroupWriteError::Groups(_)) => Box::new(other),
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
