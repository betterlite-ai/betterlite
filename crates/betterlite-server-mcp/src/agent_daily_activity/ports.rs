use std::convert::Infallible;
use std::sync::Arc;

use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access::reads::{GrantSources, HumanSources, TargetAgents};
use betterlite_auth::agent_access::resolver::{AgentAccessResolver, resolve_agent_access};
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::management_rbac::Settings;
use betterlite_db::postgres_store::diagnostics::DriverError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_server_base::management_rbac::guard::{AdminPrivileges, check_feature_access};
use betterlite_server_base::management_rbac::{FeatureAccessError, FeatureName};

pub type StoreError = DbError<DriverError>;
pub type FeatureError = FeatureAccessError<Infallible>;

pub struct AgentRow {
    pub agent_id: String,
    pub agent_name: String,
}

pub trait AgentGrants: Sync {
    fn agent_access(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<AgentAccess, AgentAccessError>> + Send;
}

impl<Grants: GrantSources, Targets: TargetAgents, Humans: HumanSources> AgentGrants
    for AgentAccessResolver<Grants, Targets, Humans>
{
    async fn agent_access(&self, auth: &UserAPIKeyAuth) -> Result<AgentAccess, AgentAccessError> {
        resolve_agent_access(self, Some(auth), false).await
    }
}

impl<Access: AgentGrants + Send> AgentGrants for Arc<Access> {
    async fn agent_access(&self, auth: &UserAPIKeyAuth) -> Result<AgentAccess, AgentAccessError> {
        self.as_ref().agent_access(auth).await
    }
}

pub trait AgentRows: Sync {
    fn all_agents(&self) -> impl Future<Output = Result<Vec<AgentRow>, StoreError>> + Send;
    fn agents_created_by(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<Vec<AgentRow>, StoreError>> + Send;
    fn agents_with_ids(
        &self,
        agent_ids: &[String],
    ) -> impl Future<Output = Result<Vec<AgentRow>, StoreError>> + Send;
}

pub trait AgentsFeatureGate: Sync {
    fn check_agents(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<(), FeatureError>> + Send;
}

pub struct AgentFeatures<Privileges> {
    pub settings: Settings,
    pub privileges: Privileges,
}

impl<Privileges: AdminPrivileges<Failure = Infallible>> AgentsFeatureGate
    for AgentFeatures<Privileges>
{
    async fn check_agents(&self, auth: &UserAPIKeyAuth) -> Result<(), FeatureError> {
        let identity = key_identity(auth);
        check_feature_access(
            identity.user_role,
            identity.user_id.as_deref(),
            FeatureName::Agents,
            &self.settings,
            &self.privileges,
        )
        .await
    }
}
