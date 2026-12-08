use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::resolved_key::auth::{AuthError, AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::member_removal_identity::identity::MemberIdentity;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_db::team_rows::membership::{Counter, LiteLLMTeamMembership, MembershipBudget};
use betterlite_db::team_rows::team::{LiteLLMTeamTable, Nullable, TeamBase, TeamFields};
use betterlite_server_base::key_fields::values::Amount;
use rust_decimal::Decimal;

use crate::team_request_contracts::bulk_members::{TeamMemberBudgetPatch, TeamMemberRef};

use crate::team_member_budgets::input::MemberBudgetLimits;
use crate::team_member_budgets::projection::BudgetLimits;

pub(crate) fn limits(
    team_member_budget: Option<Amount>,
    team_member_rpm_limit: Option<i64>,
    team_member_tpm_limit: Option<i64>,
    team_member_budget_duration: Option<&str>,
) -> MemberBudgetLimits {
    MemberBudgetLimits {
        team_member_budget,
        team_member_rpm_limit,
        team_member_tpm_limit,
        team_member_budget_duration: team_member_budget_duration.map(str::to_owned),
    }
}

pub(crate) fn member(user_id: Option<&str>, user_email: Option<&str>, role: MemberRole) -> Member {
    Member {
        base: MemberBase {
            user_id: user_id.map(str::to_owned),
            user_email: user_email.map(str::to_owned),
        },
        role,
    }
}

pub(crate) fn metadata(entries: &[(&str, &str)]) -> BTreeMap<String, JsonData> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), JsonData::String((*value).to_owned())))
        .collect()
}

pub(crate) fn identity(user_id: &str) -> MemberIdentity {
    MemberIdentity {
        user_id: Some(user_id.to_owned()),
        user_email: None,
    }
}

pub(crate) struct TeamRow {
    team_id: String,
    members: Vec<Member>,
    metadata: Option<BTreeMap<String, JsonData>>,
    organization_id: Option<String>,
    team_alias: Option<String>,
    budget_duration: Option<String>,
}

impl TeamRow {
    pub(crate) fn new(team_id: &str, members: &[Member]) -> Self {
        Self {
            team_id: team_id.to_owned(),
            members: members.to_vec(),
            metadata: None,
            organization_id: None,
            team_alias: None,
            budget_duration: None,
        }
    }

    pub(crate) fn metadata(mut self, entries: BTreeMap<String, JsonData>) -> Self {
        self.metadata = Some(entries);
        self
    }

    pub(crate) fn organization(mut self, organization_id: &str) -> Self {
        self.organization_id = Some(organization_id.to_owned());
        self
    }

    pub(crate) fn alias(mut self, team_alias: &str) -> Self {
        self.team_alias = Some(team_alias.to_owned());
        self
    }

    pub(crate) fn duration(mut self, budget_duration: &str) -> Self {
        self.budget_duration = Some(budget_duration.to_owned());
        self
    }

    pub(crate) fn build(self) -> LiteLLMTeamTable {
        LiteLLMTeamTable {
            fields: self.into_fields(),
        }
    }

    fn into_fields(self) -> TeamFields {
        let base = self.into_base();
        TeamFields {
            base,
            spend: None,
            max_parallel_requests: None,
            budget_reset_at: None,
            model_id: None,
            model_spend: Nullable(None),
            model_max_budget: Nullable(None),
            policies: None,
            allow_team_guardrail_config: Nullable(None),
            litellm_model_table: None,
            object_permission: None,
            object_permission_id: None,
            updated_at: None,
            created_at: None,
        }
    }

    fn into_base(self) -> TeamBase<String> {
        TeamBase {
            team_alias: self.team_alias,
            team_id: self.team_id,
            organization_id: self.organization_id,
            admins: Vec::new(),
            members: Vec::new(),
            members_with_roles: self.members,
            team_member_permissions: None,
            metadata: self.metadata,
            tpm_limit: None,
            rpm_limit: None,
            tpd_limit: None,
            max_budget: None,
            soft_budget: None,
            budget_duration: self.budget_duration,
            budget_limits: None,
            models: Vec::new(),
            blocked: false,
            router_settings: None,
            access_group_ids: None,
            default_team_member_models: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BudgetRow {
    pub(crate) budget_id: String,
    pub(crate) max_budget: Option<Amount>,
    pub(crate) tpm_limit: Option<i64>,
    pub(crate) rpm_limit: Option<i64>,
    pub(crate) budget_duration: Option<String>,
    pub(crate) allowed_models: Vec<String>,
}

impl BudgetRow {
    pub(crate) fn new(budget_id: &str) -> Self {
        Self {
            budget_id: budget_id.to_owned(),
            max_budget: None,
            tpm_limit: None,
            rpm_limit: None,
            budget_duration: None,
            allowed_models: Vec::new(),
        }
    }

    pub(crate) fn max_budget(mut self, cap: i64) -> Self {
        self.max_budget = Some(Amount(Decimal::from(cap)));
        self
    }

    pub(crate) fn tpm(mut self, limit: i64) -> Self {
        self.tpm_limit = Some(limit);
        self
    }

    pub(crate) fn rpm(mut self, limit: i64) -> Self {
        self.rpm_limit = Some(limit);
        self
    }

    pub(crate) fn duration(mut self, budget_duration: &str) -> Self {
        self.budget_duration = Some(budget_duration.to_owned());
        self
    }

    pub(crate) fn models(mut self, allowed_models: &[&str]) -> Self {
        self.allowed_models = allowed_models
            .iter()
            .map(|model| (*model).to_owned())
            .collect();
        self
    }

    pub(crate) fn table(&self) -> LiteLLMBudgetTable {
        LiteLLMBudgetTable {
            budget_id: Some(self.budget_id.clone()),
            soft_budget: None,
            max_budget: self.max_budget.map(|cap| cap.0),
            max_parallel_requests: None,
            tpm_limit: self.tpm_limit,
            rpm_limit: self.rpm_limit,
            tpd_limit: None,
            model_max_budget: None,
            budget_duration: self.budget_duration.clone(),
            allowed_models: Some(self.allowed_models.clone()),
            temp_budget_increase: None,
            temp_budget_expiry: None,
        }
    }

    pub(crate) fn limits(&self) -> BudgetLimits {
        BudgetLimits {
            budget_id: Some(self.budget_id.clone()),
            max_budget: self.max_budget,
            tpm_limit: self.tpm_limit,
            rpm_limit: self.rpm_limit,
            budget_duration: self.budget_duration.clone(),
            budget_reset_at: None,
            allowed_models: Some(self.allowed_models.clone()),
        }
    }
}

pub(crate) fn membership(
    team_id: &str,
    user_id: &str,
    budget_id: Option<&str>,
    budget: Option<&BudgetRow>,
) -> LiteLLMTeamMembership {
    LiteLLMTeamMembership {
        user_id: user_id.to_owned(),
        team_id: team_id.to_owned(),
        budget_id: budget_id.map(str::to_owned),
        spend: Counter::default(),
        total_spend: Counter::default(),
        litellm_budget_table: budget.map(|row| MembershipBudget::Base(row.table())),
    }
}

pub(crate) struct Patch {
    user_id: Option<String>,
    user_email: Option<String>,
    max_budget: Option<Amount>,
    tpm_limit: Option<i64>,
    rpm_limit: Option<i64>,
    budget_duration: Option<String>,
    allowed_models: Option<Vec<String>>,
    supplied: BTreeSet<String>,
}

impl Patch {
    pub(crate) fn id(user_id: &str) -> Self {
        Self {
            user_id: Some(user_id.to_owned()),
            user_email: None,
            max_budget: None,
            tpm_limit: None,
            rpm_limit: None,
            budget_duration: None,
            allowed_models: None,
            supplied: BTreeSet::new(),
        }
    }

    pub(crate) fn email(user_email: &str) -> Self {
        Self {
            user_id: None,
            user_email: Some(user_email.to_owned()),
            max_budget: None,
            tpm_limit: None,
            rpm_limit: None,
            budget_duration: None,
            allowed_models: None,
            supplied: BTreeSet::new(),
        }
    }

    pub(crate) fn max_budget(mut self, cap: i64) -> Self {
        self.max_budget = Some(Amount(Decimal::from(cap)));
        self
    }

    pub(crate) fn tpm(mut self, limit: i64) -> Self {
        self.tpm_limit = Some(limit);
        self
    }

    pub(crate) fn rpm(mut self, limit: i64) -> Self {
        self.rpm_limit = Some(limit);
        self
    }

    pub(crate) fn duration(mut self, budget_duration: &str) -> Self {
        self.budget_duration = Some(budget_duration.to_owned());
        self
    }

    pub(crate) fn models(mut self, allowed_models: &[&str]) -> Self {
        self.allowed_models = Some(
            allowed_models
                .iter()
                .map(|model| (*model).to_owned())
                .collect(),
        );
        self
    }

    pub(crate) fn supplied(mut self, fields: &[&str]) -> Self {
        self.supplied
            .extend(fields.iter().map(|field| (*field).to_owned()));
        self
    }

    pub(crate) fn build(self) -> TeamMemberBudgetPatch {
        let mut supplied = self.supplied;
        if self.max_budget.is_some() {
            supplied.insert("max_budget_in_team".to_owned());
        }
        if self.tpm_limit.is_some() {
            supplied.insert("tpm_limit".to_owned());
        }
        if self.rpm_limit.is_some() {
            supplied.insert("rpm_limit".to_owned());
        }
        if self.budget_duration.is_some() {
            supplied.insert("budget_duration".to_owned());
        }
        if self.allowed_models.is_some() {
            supplied.insert("allowed_models".to_owned());
        }
        TeamMemberBudgetPatch {
            reference: TeamMemberRef {
                user_id: self.user_id,
                user_email: self.user_email,
            },
            max_budget_in_team: self.max_budget,
            tpm_limit: self.tpm_limit,
            rpm_limit: self.rpm_limit,
            budget_duration: self.budget_duration,
            allowed_models: self.allowed_models,
            supplied_fields: supplied,
        }
    }
}

pub(crate) fn proxy_admin() -> Result<UserAPIKeyAuth, AuthError> {
    auth(&[
        ("user_id", "admin"),
        ("user_role", "proxy_admin"),
        ("token", "sk-admin"),
        ("api_key", "sk-admin"),
    ])
}

pub(crate) fn member_auth(user_id: &str) -> Result<UserAPIKeyAuth, AuthError> {
    auth(&[
        ("user_id", user_id),
        ("token", "sk-user"),
        ("api_key", "sk-user"),
    ])
}

fn auth(fields: &[(&str, &str)]) -> Result<UserAPIKeyAuth, AuthError> {
    let input: BTreeMap<String, JsonData> = fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), JsonData::String((*value).to_owned())))
        .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(input))
}
