use std::collections::BTreeMap;
use std::str::FromStr as _;

use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::{AgentKeySummary, AgentResponse};
use rust_decimal::Decimal;

use crate::agent_endpoints::agent_reads::access::AgentRegistryAccess;
use crate::agent_endpoints::agent_reads::{AgentReadError, AgentReads};

mod tests;

#[derive(Debug, thiserror::Error)]
pub enum JoinError {
    #[error(transparent)]
    Read(#[from] AgentReadError),
    #[error("the stored spend {value} is not a decimal")]
    Spend { value: String },
}

// ids_for_agent per agent in list order, each set in string order; LiteLLM's tuple over the same sets.
fn alias_ids(agents: &[AgentResponse], registry: &dyn AgentRegistryAccess) -> Vec<String> {
    let mut ids = Vec::new();
    for agent in agents {
        ids.extend(registry.ids_for_agent(&agent.agent_id));
    }
    ids
}

// The current spend of every agent's alias ids, summed as Decimals; an agent with no row keeps its spend.
pub(crate) async fn refresh_spend(
    agents: &mut [AgentResponse],
    registry: &dyn AgentRegistryAccess,
    reads: &dyn AgentReads,
) -> Result<(), JoinError> {
    let ids = alias_ids(agents, registry);
    if ids.is_empty() {
        return Ok(());
    }
    let rows = reads.spend_rows(&ids).await?;
    let mut spend_map: BTreeMap<String, f64> = BTreeMap::new();
    for row in rows {
        spend_map.insert(row.agent_id, row.spend);
    }
    for agent in agents {
        let mut matched = Vec::new();
        for alias_id in registry.ids_for_agent(&agent.agent_id) {
            if let Some(spend) = spend_map.get(&alias_id) {
                let value = spend.to_string();
                matched
                    .push(Decimal::from_str(&value).map_err(|_error| JoinError::Spend { value })?);
            }
        }
        if !matched.is_empty() {
            agent.spend = Some(matched.into_iter().sum());
        }
    }
    Ok(())
}

// The virtual keys of every agent's alias ids, in alias id order then database order; None without a match.
pub(crate) async fn attach_agent_keys(
    agents: &mut [AgentResponse],
    registry: &dyn AgentRegistryAccess,
    reads: &dyn AgentReads,
) -> Result<(), JoinError> {
    let ids = alias_ids(agents, registry);
    if ids.is_empty() {
        return Ok(());
    }
    let rows = reads.key_rows(&ids).await?;
    let mut keys_by_agent: BTreeMap<String, Vec<AgentKeySummary>> = BTreeMap::new();
    for row in rows {
        keys_by_agent
            .entry(row.agent_id)
            .or_default()
            .push(AgentKeySummary {
                token: row.token,
                key_alias: row.key_alias,
                key_name: row.key_name,
            });
    }
    for agent in agents {
        let mut matched = Vec::new();
        for alias_id in registry.ids_for_agent(&agent.agent_id) {
            if let Some(keys) = keys_by_agent.get(&alias_id) {
                matched.extend(keys.iter().cloned());
            }
        }
        agent.keys = if matched.is_empty() {
            None
        } else {
            Some(matched)
        };
    }
    Ok(())
}

// litellm_params.is_public: public_agent_groups present and sharing one alias id, false otherwise.
pub(crate) fn mark_public(
    agents: &mut [AgentResponse],
    public_groups: Option<&[String]>,
    registry: &dyn AgentRegistryAccess,
) {
    for agent in agents {
        let public = public_groups.is_some_and(|groups| {
            let ids = registry.ids_for_agent(&agent.agent_id);
            groups.iter().any(|group| ids.contains(group))
        });
        let params = agent.litellm_params.get_or_insert_with(BTreeMap::new);
        params.insert(String::from("is_public"), AgentJson::Bool(public));
    }
}
