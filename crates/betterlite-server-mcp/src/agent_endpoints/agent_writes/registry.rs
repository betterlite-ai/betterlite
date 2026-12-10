use betterlite_auth::agent_policy::AgentKillSwitchConfig as PolicyKillSwitch;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_core::agents::AgentResponse;
use betterlite_core::agents::json::AgentJson;
use thiserror::Error;

use crate::agent_credentials::error::AgentCredentialsError;
use crate::agent_credentials::kill_switch::serialize_agent_kill_switch;

// The in-memory registry writes the three routes run, B4776's registry behind them.
pub trait AgentWriteRegistry: Send + Sync {
    fn get_agent_by_name(&self, agent_name: &str) -> Option<PolicyAgent>;

    fn register_agent(&self, agent: &AgentResponse) -> Result<(), AgentWriteRegistryError>;

    fn deregister_agent(&self, agent_name: &str);
}

impl AgentWriteRegistry for AgentRegistry {
    fn get_agent_by_name(&self, agent_name: &str) -> Option<PolicyAgent> {
        AgentRegistryApi::get_agent_by_name(self, agent_name)
    }

    fn register_agent(&self, agent: &AgentResponse) -> Result<(), AgentWriteRegistryError> {
        let policy = policy_agent(agent)?;
        AgentRegistryApi::register_agent(self, policy);
        Ok(())
    }

    fn deregister_agent(&self, agent_name: &str) {
        AgentRegistryApi::deregister_agent(self, agent_name);
    }
}

#[derive(Debug, Error)]
pub enum AgentWriteRegistryError {
    #[error(transparent)]
    Credentials(#[from] AgentCredentialsError),
    #[error("the agent registry record could not be converted")]
    Convert(#[source] serde_json::Error),
    #[error("the agent registry record is not an object")]
    Shape,
}

// AgentResponse.model_validate(result): the row's kill switch is rebuilt with its secrets, as the registry keeps them.
fn policy_agent(agent: &AgentResponse) -> Result<PolicyAgent, AgentWriteRegistryError> {
    let mut document: AgentJson =
        serde_json::to_value(agent).map_err(AgentWriteRegistryError::Convert)?;
    let AgentJson::Object(fields) = &mut document else {
        return Err(AgentWriteRegistryError::Shape);
    };
    drop(fields.remove("kill_switch"));
    let text = serde_json::to_string(&document).map_err(AgentWriteRegistryError::Convert)?;
    let mut policy: PolicyAgent =
        serde_json::from_str(&text).map_err(AgentWriteRegistryError::Convert)?;
    let encoded = serialize_agent_kill_switch(agent.kill_switch.as_ref(), None)?;
    policy.kill_switch = serde_json::from_str::<Option<PolicyKillSwitch>>(&encoded)
        .map_err(AgentWriteRegistryError::Convert)?;
    Ok(policy)
}

mod tests;
