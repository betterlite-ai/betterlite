use async_trait::async_trait;
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::auth_end_users::defaults::MemberBudgetError;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReader};
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::current_spend::SpendQuery;
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::team_budget_admission::TeamAdmission;
use betterlite_auth::team_budget_admission::sources::{DefaultBudgetSource, MembershipSource};
use betterlite_core::api::request_destination::RequestData;
use betterlite_db::budget_permission_rows::LiteLLMBudgetTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_mcp::server_utils::synthetic::SyntheticMcpRequest;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_server_mcp::mcp::sampling_handler::ports::{
    SamplingBudgetCheck, SamplingBudgetRequest, SamplingCallError, SamplingEntities,
    SamplingEntityError, SamplingPipeline,
};
use chrono::{DateTime, Utc};

// the get_team_object, get_user_object and get_project_object rows the case seeds
#[derive(Default)]
pub(super) struct Entities {
    pub(super) team: Option<LiteLLMTeamTable>,
    pub(super) user: Option<LiteLLMUserTable>,
    pub(super) project: Option<ProjectTable>,
}

#[async_trait]
impl SamplingEntities for Entities {
    async fn team(&self, _team_id: &str) -> Result<Option<LiteLLMTeamTable>, SamplingEntityError> {
        Ok(self.team.clone())
    }

    async fn user(&self, _user_id: &str) -> Result<Option<LiteLLMUserTable>, SamplingEntityError> {
        Ok(self.user.clone())
    }

    async fn project(
        &self,
        _project_id: &str,
    ) -> Result<Option<ProjectTable>, SamplingEntityError> {
        Ok(self.project.clone())
    }
}

pub(super) struct MembershipRows {
    pub(super) row: Option<LiteLLMTeamMembership>,
}

#[async_trait]
impl MembershipSource for MembershipRows {
    async fn team_membership(
        &self,
        _user_id: &str,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        Ok(self.row.clone())
    }
}

// the member model check never reads spend, so the reader only has to exist
struct NoSpend;

#[async_trait]
impl SpendReader for NoSpend {
    async fn read_spend(
        &self,
        query: &SpendQuery<'_>,
    ) -> Result<rust_decimal::Decimal, SpendReadError> {
        Err(SpendReadError::Unverifiable {
            counter_key: query.counter_key.to_owned(),
        })
    }
}

struct NoDefaults;

#[async_trait]
impl DefaultBudgetSource for NoDefaults {
    async fn team_member_default(
        &self,
        _budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, MemberBudgetError> {
        Ok(None)
    }
}

struct NoDurations;

impl DurationParser for NoDurations {
    fn seconds(&self, _spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        None
    }
}

static NO_SPEND: NoSpend = NoSpend;
static NO_DEFAULTS: NoDefaults = NoDefaults;
static NO_DURATIONS: NoDurations = NoDurations;

pub(super) struct Admission {
    pub(super) memberships: MembershipRows,
}

impl Admission {
    pub(super) fn team_admission<'deps>(
        &'deps self,
        models: &'deps ModelAccessContext<'deps>,
    ) -> TeamAdmission<'deps> {
        TeamAdmission {
            reader: &NO_SPEND,
            memberships: &self.memberships,
            defaults: &NO_DEFAULTS,
            member_alerts: None,
            team_alerts: None,
            durations: &NO_DURATIONS,
            models,
            now: DateTime::UNIX_EPOCH,
        }
    }
}

// the budget scope's own text comes from the Python run and is carried in the case
pub(super) struct ScriptedBudget {
    pub(super) denial: Option<String>,
}

#[async_trait]
impl SamplingBudgetCheck for ScriptedBudget {
    async fn common_checks(
        &self,
        _request: SamplingBudgetRequest<'_>,
    ) -> Result<(), CommonChecksError> {
        let Some(message) = self.denial.as_deref() else {
            return Ok(());
        };
        Err(CommonChecksError::other(message.to_owned()))
    }
}

// access and budget refusals return before this point; no oracle case reaches the completion
pub(super) struct Unscripted;

#[async_trait]
impl SamplingPipeline for Unscripted {
    async fn enrich(
        &self,
        data: RequestData,
        _request: &SyntheticMcpRequest,
        _token: &UserAPIKeyAuth,
    ) -> Result<RequestData, SamplingCallError> {
        Ok(data)
    }

    async fn guardrails(
        &self,
        data: RequestData,
        _token: &UserAPIKeyAuth,
    ) -> Result<RequestData, SamplingCallError> {
        Ok(data)
    }

    async fn complete(&self, _data: RequestData) -> Result<ChatResponse, SamplingCallError> {
        Err(SamplingCallError::Failed(
            "the completion is not scripted".to_owned(),
        ))
    }
}
