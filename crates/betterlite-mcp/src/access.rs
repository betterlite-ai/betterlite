use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use betterlite_auth::admitted_user::{AdmittedUserError, DelegatedHuman};
use betterlite_auth::identity::AgentIdentityFailure;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::mcp_access_requirements::Settings;

use crate::ceilings::Ceilings;
use crate::ceilings::reads::CeilingReads;
use crate::server_grants::{GrantReads, ServerGrants};

pub mod attribution;
mod managed_agents;
mod methods;
mod roster;
mod rpm_limits;
mod server_access;
mod sources;
mod tests;

pub type AccessSettings = Settings;
pub type ToolsetScope = BTreeMap<String, Vec<String>>;
pub type TeamRpmLimits = BTreeMap<String, BTreeMap<String, i64>>;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AccessScope {
    #[default]
    Unscoped,
    Scoped,
    Unresolved,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ServerAccess {
    pub server_ids: Vec<String>,
    pub scope: AccessScope,
}

#[derive(Clone, Debug)]
pub struct SourceGrant {
    pub source: UserAPIKeyAuth,
    pub servers: BTreeSet<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceTeam {
    pub team_id: String,
    pub organization_id: Option<String>,
    pub member_user_ids: Vec<String>,
    pub metadata_mcp_rpm_limit: Option<BTreeMap<String, i64>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BudgetState {
    Ok,
    Exceeded,
    Failed(String),
}

#[derive(Debug, thiserror::Error)]
pub enum AccessReadError {
    #[error("{0}")]
    Failed(String),
}

#[derive(Debug, thiserror::Error)]
pub enum AccessError {
    #[error("Agent MCP policy is unavailable")]
    Identity(AgentIdentityFailure),
    #[error(transparent)]
    Reload(#[from] AdmittedUserError),
    #[error(transparent)]
    Read(#[from] AccessReadError),
}

pub trait AccessReads: Send + Sync {
    fn has_database(&self) -> bool;
    fn team(
        &self,
        team_id: &str,
        fresh: bool,
    ) -> impl Future<Output = Result<Option<SourceTeam>, AccessReadError>> + Send;
    fn team_budget_state(
        &self,
        team_id: &str,
        org_id: Option<&str>,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<BudgetState, AccessReadError>> + Send;
    fn key_declares_mcp_scope(
        &self,
        auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<bool, AccessReadError>> + Send;
    fn key_or_team_declares_toolsets(
        &self,
        auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<bool, AccessReadError>> + Send;
    fn managed_agent_ceilings(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<Vec<String>>, AccessReadError>> + Send;
}

pub trait RegistryReads: Send + Sync {
    fn expand_permission_list(&self, names: &[String]) -> Result<Vec<String>, AccessReadError>;
    fn resolve_toolset_scope(
        &self,
        ids: &[String],
        fresh: bool,
    ) -> impl Future<Output = Result<ToolsetScope, AccessReadError>> + Send;
    fn server_id_for_tool(&self, name: &str) -> Result<Option<String>, AccessReadError>;
}

pub struct McpAccess<
    R: AccessReads,
    V: RegistryReads,
    G: GrantReads,
    C: CeilingReads,
    H: DelegatedHuman,
> {
    pub settings: AccessSettings,
    pub reads: R,
    pub registry: V,
    pub grants: ServerGrants<G>,
    pub ceilings: Ceilings<C>,
    pub human: H,
}
