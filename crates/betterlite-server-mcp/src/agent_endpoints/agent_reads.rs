use async_trait::async_trait;
use betterlite_config::sections::agent_search::Settings as AgentSearchSettings;
use betterlite_core::agents::AgentResponse;
use thiserror::Error;

use crate::agent_credentials::response::JwtAgentSettings;

pub mod access;
pub(crate) mod convert;
pub mod features;
pub mod postgres;
mod tests;

// One row of the agents table's spend join.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentSpendRow {
    pub agent_id: String,
    // ast-grep-ignore: no-float-money - LiteLLM's Prisma client reads the agents table's DOUBLE PRECISION spend as a float
    pub spend: f64,
}

// One row of the key table, holding only the three fields a response may expose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentKeyRow {
    pub agent_id: String,
    pub token: String,
    pub key_alias: Option<String>,
    pub key_name: Option<String>,
}

#[derive(Debug, Error)]
pub enum AgentReadError {
    #[error("{detail}")]
    Database { detail: String },
}

// The database reads the agent routes run before they answer; B8647 builds the production one over shared.db.
#[async_trait]
pub trait AgentReads: Send + Sync {
    fn has_database(&self) -> bool;

    async fn spend_rows(&self, agent_ids: &[String]) -> Result<Vec<AgentSpendRow>, AgentReadError>;

    async fn key_rows(&self, agent_ids: &[String]) -> Result<Vec<AgentKeyRow>, AgentReadError>;

    async fn agent_row(&self, agent_id: &str) -> Result<Option<AgentResponse>, AgentReadError>;
}

// The proxy settings the list route reads once per request; B8647 implements it from config and the public group holder.
pub trait AgentListSettings: Send + Sync {
    fn public_agent_groups(&self) -> Option<Vec<String>>;

    fn jwt_agent_settings(&self) -> JwtAgentSettings;

    fn search_settings(&self) -> AgentSearchSettings;
}
