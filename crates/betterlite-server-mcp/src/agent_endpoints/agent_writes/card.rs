use betterlite_a2a::agent_card::AgentCard as A2aAgentCard;
use betterlite_a2a::agent_card::merge::merge_agent_card;
use betterlite_a2a::agent_card::merge::normalize_protocol_version;
use betterlite_core::agents::card::AgentCard;
use betterlite_core::agents::json::AgentJson;
use thiserror::Error;

use super::error::AgentWriteError;

// LiteLLM ends the proxy url with /a2a/<agent_id>, the path its A2A endpoints serve.
const A2A_PATH: &str = "/a2a/";
// supportedInterfaces is the one field of the merged card the core record cannot hold.
const SUPPORTED_INTERFACES: &str = "supportedInterfaces";

#[derive(Debug, Error)]
pub enum AgentCardMergeError {
    #[error("Unsupported protocolVersion '{version}'. Supported versions: 0.3, 1.0.")]
    UnsupportedProtocolVersion { version: String },
    #[error("the agent card could not be converted")]
    Convert(#[source] serde_json::Error),
}

// LiteLLM's _build_merged_agent_card at the betterlite-a2a card, the shape the oracle compares.
pub fn merged_agent_card(
    upstream: &AgentCard,
    agent_id: &str,
    proxy_base: &str,
    agent_name: &str,
) -> Result<A2aAgentCard, AgentCardMergeError> {
    validate_protocol_version(upstream)?;
    let card: A2aAgentCard = serde_json::from_value(
        serde_json::to_value(upstream).map_err(AgentCardMergeError::Convert)?,
    )
    .map_err(AgentCardMergeError::Convert)?;
    let card_name = upstream.name.as_deref().unwrap_or("");
    let name = if card_name.is_empty() {
        agent_name
    } else {
        card_name
    };
    let proxy_url = format!("{proxy_base}{A2A_PATH}{agent_id}");
    Ok(merge_agent_card(
        Some(&card),
        &proxy_url,
        proxy_base,
        Some(name),
        None,
    ))
}

pub(crate) fn build_merged_agent_card(
    upstream: &AgentCard,
    agent_id: &str,
    proxy_base: &str,
    agent_name: &str,
) -> Result<AgentCard, AgentWriteError> {
    let merged = merged_agent_card(upstream, agent_id, proxy_base, agent_name)?;
    let mut value = serde_json::to_value(&merged).map_err(AgentCardMergeError::Convert)?;
    if let AgentJson::Object(fields) = &mut value {
        drop(fields.remove(SUPPORTED_INTERFACES));
    }
    serde_json::from_value(value)
        .map_err(|source| AgentWriteError::from(AgentCardMergeError::Convert(source)))
}

fn validate_protocol_version(upstream: &AgentCard) -> Result<(), AgentCardMergeError> {
    let Some(version) = upstream.protocol_version.as_deref() else {
        return Ok(());
    };
    let raw = AgentJson::String(version.to_owned());
    if normalize_protocol_version(&raw).is_some() {
        return Ok(());
    }
    Err(AgentCardMergeError::UnsupportedProtocolVersion {
        version: version.to_owned(),
    })
}

mod tests;
