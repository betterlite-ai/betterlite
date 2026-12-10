use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::audit_events::identity::CallerIdentity;

use crate::team_parent_limits::request::TeamLimitRequest;

use super::error::TeamCreateError;

// The team row a create committed, with the access groups whose caches must be evicted after the commit.
pub struct InsertedTeam {
    pub team: LiteLLMTeamTable,
    pub affected_access_groups: Vec<String>,
}

// The database half of new_team, behind one port so the ordering and the failure effects stay testable.
#[async_trait]
pub trait TeamCreateBackend: Send + Sync {
    fn has_database(&self) -> bool;

    async fn team_exists(&self, team_id: &str) -> Result<bool, TeamCreateError>;

    async fn organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTable>, TeamCreateError>;

    async fn check_org_limits(
        &self,
        organization: &OrganizationTable,
        request: &TeamLimitRequest<'_>,
    ) -> Result<(), TeamCreateError>;

    async fn create_model_alias(
        &self,
        aliases: &BTreeMap<String, JsonData>,
        actor: &str,
    ) -> Result<i64, TeamCreateError>;

    async fn set_object_permission(
        &self,
        fields: &mut BTreeMap<String, JsonData>,
        is_proxy_admin: bool,
    ) -> Result<(), TeamCreateError>;

    async fn insert_team(
        &self,
        fields: BTreeMap<String, JsonData>,
    ) -> Result<InsertedTeam, TeamCreateError>;

    async fn invalidate_access_groups(&self, groups: &[String]) -> Result<(), TeamCreateError>;

    async fn add_members(
        &self,
        team: &mut LiteLLMTeamTable,
        roster: &[Member],
        caller: &UserAPIKeyAuth,
        proxy_admin_name: &str,
    ) -> Result<(), TeamCreateError>;
}

pub struct TeamCreateAuditEntry<'entry> {
    pub object_id: &'entry str,
    pub after_value: &'entry str,
    pub litellm_changed_by: Option<&'entry str>,
    pub caller: &'entry CallerIdentity,
    pub litellm_proxy_admin_name: Option<&'entry str>,
}

// B065's create_object_audit_log, scheduled after the response is ready and never failing the create.
pub trait TeamCreateAudit: Send + Sync {
    fn is_enabled(&self) -> bool;

    fn schedule(&self, entry: &TeamCreateAuditEntry<'_>);
}
