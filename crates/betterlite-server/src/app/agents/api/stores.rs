use std::error::Error as StdError;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::agent_store::AgentIdentityStore;
use betterlite_auth::agent_store::agent::load;
use betterlite_auth::identity::{AgentIdentityFailure, FailureCode};
use betterlite_config::sections::includes::{
    ConfigMap, IncludeError, read_config, resolve_includes,
};
use betterlite_config::sections::settings::{JsonValue, Section};
use betterlite_core::agents::json::AgentJson;
use betterlite_server_mcp::agent_credentials::kill_switch::serialize_agent_kill_switch;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    AgentRowLookup, KnownAgent, PortFailure, PublicGroupConfigWriter,
};
use betterlite_server_mcp::agent_endpoints::agent_reads::AgentReads as _;
use betterlite_server_mcp::agent_endpoints::agent_reads::postgres::PgAgentReads;
use betterlite_server_mcp::agent_endpoints::identity_admin::routes::IdentityStatusReads;
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::save::save_config;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::callback_config::ports::ConfigSaver;
use betterlite_server_ops::config_fields::error::ConfigFieldError;
use betterlite_server_ops::config_fields::ports::object_entries;
use betterlite_server_ops::signup_defaults_routes::state::SettingsSource as _;
use thiserror::Error;
use tokio::task::{JoinError, JoinSet};

use crate::state::auth_request_policy::LivePolicy;

const PUBLIC_AGENT_GROUPS: &str = "public_agent_groups";

// B4781's status reads over B4773's store; LiteLLM builds the store without a database too, and its read then fails
#[derive(Clone)]
pub struct StoreIdentityStatus {
    pub store: Option<AgentIdentityStore>,
}

impl IdentityStatusReads for StoreIdentityStatus {
    async fn agent(&self, agent_id: &str) -> Result<Option<PolicyAgent>, AgentIdentityFailure> {
        let Some(store) = self.store.as_ref() else {
            return Err(AgentIdentityFailure {
                code: FailureCode::PolicyUnavailable,
                message: String::from("Agent policy could not be loaded"),
            });
        };
        load(store, agent_id).await
    }
}

// agents_table(prisma_client).find_unique through B4784's read, with the row's kill switch written back out with its secrets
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
        let Some(agent) = found else {
            return Ok(None);
        };
        let stored =
            serialize_agent_kill_switch(agent.kill_switch.as_ref(), None).map_err(|error| {
                PortFailure {
                    source: Box::new(error),
                }
            })?;
        let kill_switch =
            serde_json::from_str::<AgentJson>(&stored).map_err(|error| PortFailure {
                source: Box::new(error),
            })?;
        Ok(Some(KnownAgent {
            agent_id: agent.agent_id,
            agent_name: agent.agent_name,
            kill_switch: Some(kill_switch),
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
    #[error("the config file read did not finish: {0}")]
    Join(#[from] JoinError),
    #[error("the config file read never ran")]
    NotRun,
}

// proxy_config.save_config with litellm_settings.public_agent_groups set, through the live config the settings routes save
pub struct SettingsGroupWriter {
    pub policy: Arc<LivePolicy>,
}

impl SettingsGroupWriter {
    async fn write(&self, groups: &[String]) -> Result<(), GroupWriteError> {
        let state = &self.policy.store.state;
        let mut staged = state.config.settings_snapshot().await;
        // the running flag, which the config saver requires before it writes the database
        if state.database.is_some() && staged.store_model_in_db {
            let saved = database_edit(&staged, groups)?;
            return Ok(ConfigSaver::save_config(self.policy.as_ref(), saved).await?);
        }
        // LiteLLM's save_config rewrites the YAML file: includes merged in, environment references left as written
        let root = staged.config_file_path.clone();
        let mut tasks = JoinSet::new();
        tasks.spawn_blocking(move || resolve_includes(read_config(&root)?, &root));
        let file = tasks.join_next().await.ok_or(GroupWriteError::NotRun)???;
        let mut saved = ConfigWithBaseline::from_values(with_groups(file, groups)?);
        Ok(save_config(&mut staged, &mut saved, false, None).await?)
    }
}

// the snapshot the list was edited against stays the baseline, so a settings save in between survives
pub(super) fn database_edit(
    staged: &ProxyConfigState,
    groups: &[String],
) -> Result<ConfigWithBaseline, GroupWriteError> {
    let baseline = staged.snapshot();
    let values = with_groups(baseline.clone(), groups)?;
    Ok(ConfigWithBaseline::with_baseline(values, baseline))
}

#[async_trait]
impl PublicGroupConfigWriter for SettingsGroupWriter {
    async fn save_public_groups(&self, groups: &[String]) -> Result<(), PortFailure> {
        let Err(error) = self.write(groups).await else {
            return Ok(());
        };
        // a save error stays the ConfigStateError itself, so the route can find ConfigOwned by downcasting
        let source: Box<dyn StdError + Send + Sync> = match error {
            GroupWriteError::Save(saved) => Box::new(saved),
            other @ (GroupWriteError::Settings(_)
            | GroupWriteError::Read(_)
            | GroupWriteError::Join(_)
            | GroupWriteError::NotRun) => Box::new(other),
        };
        Err(PortFailure { source })
    }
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
