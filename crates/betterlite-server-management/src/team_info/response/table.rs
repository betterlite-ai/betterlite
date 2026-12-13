use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::model_budget_values::usage_report::ModelBudgetUsage;
use betterlite_db::budget_permission_rows::{
    JsonData, LiteLLMBudgetTableFull, LiteLLMObjectPermissionTable, Timestamp,
};
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::aliases::LiteLLMModelTable;
use betterlite_db::team_rows::member::{BudgetLimitEntry, Member, MemberRole};
use betterlite_db::team_rows::team::{LiteLLMTeamTable, Nullable, TeamBase, TeamFields};
use rust_decimal::Decimal;
use serde::Serialize;

use crate::team_fields::rows::TeamEditAccess;
use crate::team_info::source::UserRow;

#[derive(Debug, Clone, Serialize)]
pub struct TeamInfoMember {
    pub user_id: Option<String>,
    pub user_email: Option<String>,
    pub role: MemberRole,
    pub user_alias: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TeamAccessGroupModelGrant {
    pub access_group_id: String,
    pub access_group_name: String,
    pub models: Vec<String>,
    pub mcp_server_ids: Vec<String>,
    pub agent_ids: Vec<String>,
}

// The TeamBase columns of LiteLLM's team row, with the roster projected to TeamInfoMember.
#[derive(Debug, Clone, Serialize)]
pub struct TeamInfoTeamBase {
    pub team_alias: Option<String>,
    pub team_id: String,
    pub organization_id: Option<String>,
    pub admins: Vec<String>,
    pub members: Vec<String>,
    pub members_with_roles: Vec<TeamInfoMember>,
    pub team_member_permissions: Option<Vec<String>>,
    pub metadata: Option<BTreeMap<String, JsonData>>,
    pub tpm_limit: Option<i64>,
    pub rpm_limit: Option<i64>,
    pub tpd_limit: Option<i64>,
    #[serde(serialize_with = "rust_decimal::serde::float_option::serialize")]
    pub max_budget: Option<Decimal>,
    #[serde(serialize_with = "rust_decimal::serde::float_option::serialize")]
    pub soft_budget: Option<Decimal>,
    pub budget_duration: Option<String>,
    pub budget_limits: Option<Vec<BudgetLimitEntry>>,
    pub models: Vec<String>,
    pub blocked: bool,
    pub router_settings: Option<BTreeMap<String, JsonData>>,
    pub access_group_ids: Option<Vec<String>>,
    pub default_team_member_models: Option<Vec<String>>,
}

// The remaining team columns plus the eight TeamInfoResponseObjectTeamTable fields, flattened.
#[derive(Debug, Clone, Serialize)]
pub struct TeamInfoTeamExtra {
    #[serde(serialize_with = "rust_decimal::serde::float_option::serialize")]
    pub spend: Option<Decimal>,
    pub max_parallel_requests: Option<i64>,
    pub budget_reset_at: Option<Timestamp>,
    pub model_id: Option<i64>,
    pub model_spend: Nullable<BTreeMap<String, JsonData>>,
    pub model_max_budget: Nullable<BTreeMap<String, JsonData>>,
    pub policies: Option<Vec<String>>,
    pub allow_team_guardrail_config: Nullable<bool>,
    pub litellm_model_table: Option<LiteLLMModelTable>,
    pub object_permission: Option<LiteLLMObjectPermissionTable>,
    pub object_permission_id: Option<String>,
    pub updated_at: Option<Timestamp>,
    pub created_at: Option<Timestamp>,
    // pydantic writes the budget row's datetimes with a trailing Z, not a zone-less stored timestamp
    #[serde(serialize_with = "crate::customer_create::rows::serialize_budget_table")]
    pub team_member_budget_table: Option<LiteLLMBudgetTableFull>,
    pub access_group_models: Option<Vec<String>>,
    pub access_group_mcp_server_ids: Option<Vec<String>>,
    pub access_group_agent_ids: Option<Vec<String>>,
    pub access_group_details: Option<Vec<TeamAccessGroupModelGrant>>,
    pub organization_models: Option<Vec<String>>,
    pub model_max_budget_usage: BTreeMap<String, ModelBudgetUsage>,
    pub caller_edit_access: TeamEditAccess,
}

// LiteLLM_TeamTable with the eight TeamInfoResponseObjectTeamTable fields, flattened over the base.
#[derive(Debug, Clone, Serialize)]
pub struct TeamInfoTeamTable {
    #[serde(flatten)]
    pub base: TeamInfoTeamBase,
    #[serde(flatten)]
    pub extra: TeamInfoTeamExtra,
}

impl TeamInfoTeamTable {
    #[must_use]
    pub fn new(team: LiteLLMTeamTable) -> Self {
        let fields = team.fields;
        let extra = Self::extra_from(&fields);
        let base = Self::base_from(fields.base);
        Self { base, extra }
    }

    fn base_from(base: TeamBase<String>) -> TeamInfoTeamBase {
        TeamInfoTeamBase {
            team_alias: base.team_alias,
            team_id: base.team_id,
            organization_id: base.organization_id,
            admins: base.admins,
            members: base.members,
            members_with_roles: base
                .members_with_roles
                .into_iter()
                .map(TeamInfoMember::from_member)
                .collect(),
            team_member_permissions: base.team_member_permissions,
            metadata: base.metadata,
            tpm_limit: base.tpm_limit,
            rpm_limit: base.rpm_limit,
            tpd_limit: base.tpd_limit,
            max_budget: base.max_budget,
            soft_budget: base.soft_budget,
            budget_duration: base.budget_duration,
            budget_limits: base.budget_limits,
            models: base.models,
            blocked: base.blocked,
            router_settings: base.router_settings,
            access_group_ids: base.access_group_ids,
            default_team_member_models: base.default_team_member_models,
        }
    }

    fn extra_from(fields: &TeamFields) -> TeamInfoTeamExtra {
        TeamInfoTeamExtra {
            spend: fields.spend,
            max_parallel_requests: fields.max_parallel_requests,
            budget_reset_at: fields.budget_reset_at,
            model_id: fields.model_id,
            model_spend: fields.model_spend.clone(),
            model_max_budget: fields.model_max_budget.clone(),
            policies: fields.policies.clone(),
            allow_team_guardrail_config: fields.allow_team_guardrail_config.clone(),
            litellm_model_table: fields.litellm_model_table.clone(),
            object_permission: fields.object_permission.clone(),
            object_permission_id: fields.object_permission_id.clone(),
            updated_at: fields.updated_at,
            created_at: fields.created_at,
            team_member_budget_table: None,
            access_group_models: None,
            access_group_mcp_server_ids: None,
            access_group_agent_ids: None,
            access_group_details: None,
            organization_models: None,
            model_max_budget_usage: BTreeMap::new(),
            caller_edit_access: TeamEditAccess::None,
        }
    }

    // The sorted unique ids the one hydration query binds, or none when every member is email-only.
    #[must_use]
    pub fn hydration_ids(&self) -> Vec<String> {
        let ids: BTreeSet<String> = self
            .base
            .members_with_roles
            .iter()
            .filter_map(|member| member.user_id.clone())
            .collect();
        ids.into_iter().collect()
    }

    pub fn hydrate(&mut self, users: &[UserRow]) {
        let rows: BTreeMap<&str, &UserRow> = users
            .iter()
            .map(|row| (row.user_id.as_str(), row))
            .collect();
        for member in &mut self.base.members_with_roles {
            let Some(row) = member
                .user_id
                .as_deref()
                .and_then(|user_id| rows.get(user_id))
            else {
                continue;
            };
            let keeps_email = member
                .user_email
                .as_deref()
                .is_some_and(|email| !email.is_empty());
            if !keeps_email {
                member.user_email = row.user_email.clone();
            }
            member.user_alias = row.user_alias.clone();
        }
    }

    // first-seen group order in the details, set unions in the three flattened fields
    pub fn resolve_access_groups(
        &mut self,
        ids: &[String],
        groups: &BTreeMap<String, AccessGroupTable>,
    ) {
        let mut seen = BTreeSet::new();
        let resolved: Vec<&AccessGroupTable> = ids
            .iter()
            .filter(|id| seen.insert(id.as_str()))
            .filter_map(|id| groups.get(id.as_str()))
            .collect();
        let mut models = BTreeSet::new();
        let mut servers = BTreeSet::new();
        let mut agents = BTreeSet::new();
        for group in &resolved {
            models.extend(group.access_model_names.iter().cloned());
            servers.extend(group.access_mcp_server_ids.iter().cloned());
            agents.extend(group.access_agent_ids.iter().cloned());
        }
        self.extra.access_group_models = Some(models.into_iter().collect());
        self.extra.access_group_mcp_server_ids = Some(servers.into_iter().collect());
        self.extra.access_group_agent_ids = Some(agents.into_iter().collect());
        self.extra.access_group_details = Some(
            resolved
                .into_iter()
                .map(|group| TeamAccessGroupModelGrant {
                    access_group_id: group.access_group_id.clone(),
                    access_group_name: group.access_group_name.clone(),
                    models: group.access_model_names.clone(),
                    mcp_server_ids: group.access_mcp_server_ids.clone(),
                    agent_ids: group.access_agent_ids.clone(),
                })
                .collect(),
        );
    }
}

impl TeamInfoMember {
    fn from_member(member: Member) -> Self {
        Self {
            user_id: member.base.user_id,
            user_email: member.base.user_email,
            role: member.role,
            user_alias: None,
        }
    }
}
