use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_policy::{
    AgentKillSwitchAuth as PolicyAuth, AgentKillSwitchConfig as PolicyKillSwitch,
    AgentKillSwitchMethod as PolicyMethod,
};
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi};
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::kill_switch::ApiKeyHeader;
use betterlite_core::agents::{
    AgentKillSwitchAuth, AgentKillSwitchConfig, AgentKillSwitchMethod, AgentKillSwitchResult,
};
use serde_json::value::RawValue;
use thiserror::Error;

use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::sink::AuditEventSink;
use betterlite_server_management::kill_switch_management::client::KillSwitchHttpClient;
use betterlite_server_management::kill_switch_management::delivery::{
    DEFAULT_TIMEOUT, fire_kill_switch,
};

// an agent as the registry or the agents table returns it, the kill switch typed so its credentials stay SecretString
#[derive(Clone)]
pub struct KnownAgent {
    pub agent_id: String,
    pub agent_name: String,
    pub kill_switch: Option<AgentKillSwitchConfig>,
}

// headers and query_params can carry credentials too, so Debug names only whether a switch is configured
impl fmt::Debug for KnownAgent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let configured = self.kill_switch.as_ref().map(|_switch| "[redacted]");
        f.debug_struct("KnownAgent")
            .field("agent_id", &self.agent_id)
            .field("agent_name", &self.agent_name)
            .field("kill_switch", &configured)
            .finish()
    }
}

// agents_table(prisma_client).find_unique: None for an agent that has no row, as a config.yaml agent has none
#[async_trait]
pub trait AgentRowLookup: Send + Sync {
    async fn agent_row(&self, agent_id: &str) -> Result<Option<KnownAgent>, PortFailure>;
}

// AGENT_REGISTRY.get_agent_by_id and AGENT_REGISTRY.ids_for_agent
pub trait AgentRegistryLookup: Send + Sync {
    fn agent_by_id(&self, agent_id: &str) -> Option<KnownAgent>;
    fn ids_for_agent(&self, agent_id: &str) -> BTreeSet<String>;
}

// litellm.public_agent_groups, None until a route sets it the way LiteLLM's module global starts out
pub trait PublicGroupStore: Send + Sync {
    fn groups(&self) -> Option<Vec<String>>;
    fn set_groups(&self, groups: Vec<String>);
}

// make_agent_public's duplicate check: the agent and every id the registry knows it by
#[derive(Debug)]
pub struct GroupAppend {
    pub agent_id: String,
    pub known_ids: BTreeSet<String>,
}

impl GroupAppend {
    #[must_use]
    pub fn already_public(&self, current: &[String]) -> bool {
        current
            .iter()
            .any(|listed_id| self.known_ids.contains(listed_id))
    }

    // the list with the agent appended, or None when one of its ids is listed already
    #[must_use]
    pub fn appended(self, mut current: Vec<String>) -> Option<Vec<String>> {
        if self.already_public(&current) {
            return None;
        }
        current.push(self.agent_id);
        Some(current)
    }
}

// proxy_config.get_config then save_config: an append checks and extends the list it saves, so a concurrent one stays
#[async_trait]
pub trait PublicGroupConfigWriter: Send + Sync {
    async fn append_public_group(
        &self,
        append: GroupAppend,
        groups: Arc<dyn PublicGroupStore>,
    ) -> Result<Option<Vec<String>>, PortFailure>;
    async fn save_public_groups(
        &self,
        groups: &[String],
        running: Arc<dyn PublicGroupStore>,
    ) -> Result<(), PortFailure>;
}

// fire_kill_switch: the mount supplies the client and the route callers get whatever came back
#[async_trait]
pub trait KillSwitchTrigger: Send + Sync {
    async fn fire(&self, agent_id: &str, config: &AgentKillSwitchConfig) -> AgentKillSwitchResult;
}

// default_kill_switch_audit_log_writer, which B065's create_audit_log_for_update implements
#[async_trait]
pub trait KillSwitchAuditWriter: Send + Sync {
    async fn write(&self, record: AuditLogRecord);
}

// the mount's port implementations live in crates this one cannot name, so a failure carries its cause boxed
#[derive(Debug, Error)]
#[error("{source}")]
pub struct PortFailure {
    #[source]
    pub source: Box<dyn StdError + Send + Sync>,
}

impl AgentRegistryLookup for AgentRegistry {
    fn agent_by_id(&self, agent_id: &str) -> Option<KnownAgent> {
        let agent = self.get_agent_by_id(agent_id)?;
        let kill_switch = match agent.kill_switch.map(core_kill_switch).transpose() {
            Ok(converted) => converted,
            Err(_unreadable) => {
                // the serde error can quote a configured value, so the log names only the agent
                tracing::error!(
                    agent_id,
                    "the registry agent's kill switch could not be converted"
                );
                None
            }
        };
        Some(KnownAgent {
            agent_id: agent.agent_id,
            agent_name: agent.agent_name,
            kill_switch,
        })
    }

    fn ids_for_agent(&self, agent_id: &str) -> BTreeSet<String> {
        AgentRegistryApi::ids_for_agent(self, agent_id)
    }
}

// the registry keeps betterlite_auth's copy of the switch; its maps and SecretString credentials move over as they are
fn core_kill_switch(policy: PolicyKillSwitch) -> Result<AgentKillSwitchConfig, serde_json::Error> {
    // destructured, so a field added to either copy fails the build here instead of being dropped
    let PolicyKillSwitch {
        url,
        method,
        headers,
        query_params,
        body,
        auth,
    } = policy;
    let address = serde_json::to_value(&url)?;
    Ok(AgentKillSwitchConfig {
        url: serde_json::from_value(address)?,
        method: core_method(&method),
        headers,
        query_params,
        body: body.map(core_body).transpose()?,
        auth: auth.map(core_auth).transpose()?,
    })
}

fn core_body(
    fields: BTreeMap<String, Box<RawValue>>,
) -> Result<BTreeMap<String, AgentJson>, serde_json::Error> {
    fields
        .into_iter()
        .map(|(key, raw)| serde_json::from_str(raw.get()).map(|value| (key, value)))
        .collect()
}

fn core_auth(auth: PolicyAuth) -> Result<AgentKillSwitchAuth, serde_json::Error> {
    Ok(match auth {
        PolicyAuth::Bearer { token } => AgentKillSwitchAuth::Bearer { token },
        PolicyAuth::ApiKey {
            header_name,
            api_key,
        } => AgentKillSwitchAuth::ApiKey {
            header_name: ApiKeyHeader(serde_json::from_value(serde_json::to_value(&header_name)?)?),
            api_key,
        },
        PolicyAuth::Basic { username, password } => {
            AgentKillSwitchAuth::Basic { username, password }
        }
    })
}

const fn core_method(method: &PolicyMethod) -> AgentKillSwitchMethod {
    match method {
        PolicyMethod::Post => AgentKillSwitchMethod::Post,
        PolicyMethod::Put => AgentKillSwitchMethod::Put,
        PolicyMethod::Patch => AgentKillSwitchMethod::Patch,
        PolicyMethod::Delete => AgentKillSwitchMethod::Delete,
        PolicyMethod::Get => AgentKillSwitchMethod::Get,
    }
}

// the real trigger: fire_kill_switch with the client the mount wired and its default timeout
pub struct DeliveringTrigger<Client> {
    pub client: Client,
}

#[async_trait]
impl<Client> KillSwitchTrigger for DeliveringTrigger<Client>
where
    Client: KillSwitchHttpClient,
{
    async fn fire(&self, agent_id: &str, config: &AgentKillSwitchConfig) -> AgentKillSwitchResult {
        fire_kill_switch(agent_id, config, &self.client, DEFAULT_TIMEOUT).await
    }
}

#[async_trait]
impl KillSwitchAuditWriter for AuditEventSink {
    async fn write(&self, record: AuditLogRecord) {
        self.create_audit_log_for_update(record).await;
    }
}
