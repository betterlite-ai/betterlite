use std::collections::BTreeMap;
use std::str::FromStr as _;

use async_trait::async_trait;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::{AgentKeySummary, AgentResponse};
use rust_decimal::Decimal;

use crate::agent_endpoints::agent_reads::access::AgentRegistryAccess;
use crate::agent_endpoints::agent_reads::{AgentKeyRow, AgentReadError, AgentReads, AgentSpendRow};

mod tests;

#[derive(Debug, thiserror::Error)]
pub enum JoinError {
    #[error(transparent)]
    Read(#[from] AgentReadError),
    #[error("the stored spend {value} is not a decimal")]
    Spend {
        value: String,
        #[source]
        source: rust_decimal::Error,
    },
    #[error("the spend sum overflows")]
    Overflow,
}

// The read of one row type and the effect of its matched rows on one agent.
#[async_trait]
pub(crate) trait AgentJoin: Sized {
    async fn read(reads: &dyn AgentReads, ids: &[String]) -> Result<Vec<Self>, AgentReadError>;
    fn row_agent_id(&self) -> &str;
    fn apply(agent: &mut AgentResponse, matched: Vec<&Self>) -> Result<(), JoinError>;
}

#[async_trait]
impl AgentJoin for AgentSpendRow {
    async fn read(reads: &dyn AgentReads, ids: &[String]) -> Result<Vec<Self>, AgentReadError> {
        reads.spend_rows(ids).await
    }
    fn row_agent_id(&self) -> &str {
        &self.agent_id
    }
    fn apply(agent: &mut AgentResponse, matched: Vec<&Self>) -> Result<(), JoinError> {
        if matched.is_empty() {
            return Ok(());
        }
        let mut sum = Decimal::ZERO;
        for row in matched {
            let value = row.spend.to_string();
            let parsed =
                Decimal::from_str(&value).map_err(|source| JoinError::Spend { value, source })?;
            sum = sum.checked_add(parsed).ok_or(JoinError::Overflow)?;
        }
        agent.spend = Some(sum);
        Ok(())
    }
}

#[async_trait]
impl AgentJoin for AgentKeyRow {
    async fn read(reads: &dyn AgentReads, ids: &[String]) -> Result<Vec<Self>, AgentReadError> {
        reads.key_rows(ids).await
    }
    fn row_agent_id(&self) -> &str {
        &self.agent_id
    }
    fn apply(agent: &mut AgentResponse, matched: Vec<&Self>) -> Result<(), JoinError> {
        let keys: Vec<AgentKeySummary> = matched.into_iter().map(summary).collect();
        agent.keys = (!keys.is_empty()).then_some(keys);
        Ok(())
    }
}

// The read rows grouped by the alias id that matched them, in database order.
fn rows_by_alias<T>(rows: Vec<T>, row_agent_id: fn(&T) -> &str) -> BTreeMap<String, Vec<T>> {
    let mut grouped: BTreeMap<String, Vec<T>> = BTreeMap::new();
    for row in rows {
        let agent_id = row_agent_id(&row).to_owned();
        grouped.entry(agent_id).or_default().push(row);
    }
    grouped
}

// An agent's rows, walking its alias ids in string order.
fn matched_rows<'row, T>(
    agent: &AgentResponse,
    registry: &dyn AgentRegistryAccess,
    grouped: &'row BTreeMap<String, Vec<T>>,
) -> Vec<&'row T> {
    let mut matched = Vec::new();
    for alias_id in registry.ids_for_agent(&agent.agent_id) {
        if let Some(rows) = grouped.get(&alias_id) {
            matched.extend(rows.iter());
        }
    }
    matched
}

// One left join: the alias ids of every agent, one read of the row type, its rows applied per agent.
pub(crate) async fn join<T>(
    agents: &mut [AgentResponse],
    registry: &dyn AgentRegistryAccess,
    reads: &dyn AgentReads,
) -> Result<(), JoinError>
where
    T: AgentJoin,
{
    let mut ids = Vec::new();
    for agent in agents.iter() {
        ids.extend(registry.ids_for_agent(&agent.agent_id));
    }
    if ids.is_empty() {
        return Ok(());
    }
    let grouped = rows_by_alias(T::read(reads, &ids).await?, T::row_agent_id);
    for agent in agents {
        let matched = matched_rows(agent, registry, &grouped);
        T::apply(agent, matched)?;
    }
    Ok(())
}

fn summary(row: &AgentKeyRow) -> AgentKeySummary {
    AgentKeySummary {
        token: row.token.clone(),
        key_alias: row.key_alias.clone(),
        key_name: row.key_name.clone(),
    }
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
