use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::agent_store::AgentIdentityStore;
use betterlite_auth::agent_store::agent::load;
use betterlite_auth::identity::{AgentIdentityFailure, FailureCode};
use betterlite_config::sections::settings::{JsonValue, Section};
use betterlite_core::agents::json::AgentJson;
use betterlite_server_mcp::agent_credentials::kill_switch::serialize_agent_kill_switch;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    AgentRowLookup, KnownAgent, PortFailure, PublicGroupConfigWriter,
};
use betterlite_server_mcp::agent_endpoints::agent_reads::AgentReads as _;
use betterlite_server_mcp::agent_endpoints::agent_reads::postgres::PgAgentReads;
use betterlite_server_mcp::agent_endpoints::identity_admin::routes::IdentityStatusReads;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_ops::cache_settings_update::route::StoreModelInDbSettings as _;
use betterlite_server_ops::callback_config::ports::ConfigSaver;
use betterlite_server_ops::config_fields::ports::object_entries;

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

// proxy_config.save_config with litellm_settings.public_agent_groups set, through the live config the settings routes save
pub struct SettingsGroupWriter {
    pub policy: Arc<LivePolicy>,
}

#[async_trait]
impl PublicGroupConfigWriter for SettingsGroupWriter {
    async fn save_public_groups(&self, groups: &[String]) -> Result<(), PortFailure> {
        // LiteLLM rewrites the YAML file without store_model_in_db; betterlite keeps that change in memory only
        if !self.policy.store_model_in_db() {
            return Ok(());
        }
        let mut values = self.policy.store.state.config.lock().await.snapshot();
        let section = Section::LitellmSettings.name();
        let mut settings = object_entries(values.get(section)).map_err(|error| PortFailure {
            source: Box::new(error),
        })?;
        let listed = groups.iter().cloned().map(JsonValue::String).collect();
        settings.insert(PUBLIC_AGENT_GROUPS.to_owned(), JsonValue::Array(listed));
        values.insert(
            section.to_owned(),
            JsonValue::Object(settings.into_iter().collect()),
        );
        let saved = ConfigWithBaseline::from_values(values);
        ConfigSaver::save_config(self.policy.as_ref(), saved)
            .await
            .map_err(|error| PortFailure {
                source: Box::new(error),
            })
    }
}
