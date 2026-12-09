use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_core::agents::AgentResponse as CoreAgent;
use thiserror::Error;

use crate::agent_credentials::kill_switch::parse_agent_kill_switch;

#[derive(Debug, Error)]
pub(crate) enum AgentConvertError {
    #[error("the agent record could not be serialized")]
    Serialize(#[source] serde_json::Error),
    #[error("the agent record does not fit the typed agent model")]
    Record(#[source] serde_json::Error),
}

// The registry hands out policy records; health, ranking and redaction read the typed core record.
pub(crate) fn core_agent(agent: &PolicyAgent) -> Result<CoreAgent, AgentConvertError> {
    let mut document = serde_json::to_value(agent).map_err(AgentConvertError::Serialize)?;
    let kill_switch = document
        .as_object_mut()
        .and_then(|fields| fields.remove("kill_switch"));
    let mut converted: CoreAgent =
        serde_json::from_value(document).map_err(AgentConvertError::Record)?;
    converted.kill_switch = parse_agent_kill_switch(kill_switch.as_ref());
    Ok(converted)
}
