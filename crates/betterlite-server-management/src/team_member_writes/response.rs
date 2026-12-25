use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::audit_events::record::timestamp_text;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::member_request_contracts::members::TeamMemberUpdateRequest;

// TeamAddMemberResponse: the updated team row with the two write results appended.
#[derive(Debug, Clone, Serialize)]
pub struct TeamAddMemberResponse {
    #[serde(flatten)]
    pub team: LiteLLMTeamTable,
    pub updated_users: Vec<LiteLLMUserTable>,
    pub updated_team_memberships: Vec<LiteLLMTeamMembership>,
}

// TeamMemberUpdateResponse: the request's own limits echoed back, nulls included, and no role.
#[derive(Debug, Clone, Serialize)]
pub struct TeamMemberUpdateResponse {
    pub user_id: String,
    pub user_email: Option<String>,
    pub team_id: String,
    #[serde(serialize_with = "rust_decimal::serde::float_option::serialize")]
    pub max_budget_in_team: Option<Decimal>,
    pub tpm_limit: Option<i64>,
    pub rpm_limit: Option<i64>,
    pub budget_duration: Option<String>,
    pub allowed_models: Option<Vec<String>>,
    #[serde(serialize_with = "rust_decimal::serde::float_option::serialize")]
    pub temp_budget_increase: Option<Decimal>,
    pub temp_budget_expiry: Option<String>,
}

impl TeamMemberUpdateResponse {
    #[must_use]
    pub fn echo(team_id: &str, user_id: String, request: &TeamMemberUpdateRequest) -> Self {
        Self {
            user_id,
            user_email: request.base.user_email.clone(),
            team_id: team_id.to_owned(),
            max_budget_in_team: request.max_budget_in_team,
            tpm_limit: request.tpm_limit,
            rpm_limit: request.rpm_limit,
            budget_duration: request.budget_duration.clone(),
            allowed_models: request.allowed_models.clone(),
            temp_budget_increase: request.temp_budget_increase,
            temp_budget_expiry: request.temp_budget_expiry.map(pydantic_datetime),
        }
    }
}

// pydantic's datetime JSON: six fractional digits when present, Z for UTC and the offset otherwise
fn pydantic_datetime(timestamp: Timestamp) -> String {
    match timestamp {
        Timestamp::Aware(time) => timestamp_text(time, "Z"),
        Timestamp::Naive(time) => timestamp_text(time.and_utc().fixed_offset(), "Z"),
    }
}
