use std::collections::BTreeSet;

use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::{ResetClocks, budget_duration_error};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::member_removal_identity::identity::MemberIdentity;
use jiff::tz::TimeZoneDatabase;
use serde::{Deserialize, Serialize};

use crate::management_envelopes::ResourceResponse;
use betterlite_server_base::key_fields::values::Amount;

use super::TeamContractError;
use super::shared::{
    MAX_BULK_BUDGET_UPDATES, MAX_BULK_TEAM_MEMBER_DELETES, check_member_count, decode_request,
    object,
};
use super::values::BudgetSource;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamMemberRef {
    pub user_id: Option<String>,
    pub user_email: Option<String>,
}

impl TeamMemberRef {
    pub fn from_value(value: &JsonData) -> Result<Self, TeamContractError> {
        let reference: Self = decode_request(value)?;
        let identity = team_identity(reference.user_id, reference.user_email)?;
        reject_both_identifiers(&identity)?;
        Ok(Self::from(identity))
    }
}

impl From<MemberIdentity> for TeamMemberRef {
    fn from(identity: MemberIdentity) -> Self {
        Self {
            user_id: identity.user_id,
            user_email: identity.user_email,
        }
    }
}

fn team_identity(
    user_id: Option<String>,
    user_email: Option<String>,
) -> Result<MemberIdentity, TeamContractError> {
    MemberIdentity::new(user_id, user_email).map_err(|source| TeamContractError::Validation {
        message: source.to_string(),
    })
}

fn reject_both_identifiers(identity: &MemberIdentity) -> Result<(), TeamContractError> {
    if identity.user_id.is_some() && identity.user_email.is_some() {
        return Err(TeamContractError::Validation {
            message: "Each member must be identified by exactly one of user_id or user_email"
                .to_owned(),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TeamMemberBudgetPatch {
    #[serde(flatten)]
    pub reference: TeamMemberRef,
    pub max_budget_in_team: Option<Amount>,
    pub tpm_limit: Option<i64>,
    pub rpm_limit: Option<i64>,
    pub budget_duration: Option<String>,
    pub allowed_models: Option<Vec<String>>,
    #[serde(skip)]
    pub supplied_fields: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TeamMemberPatchInput {
    user_id: Option<String>,
    user_email: Option<String>,
    max_budget_in_team: Option<Amount>,
    tpm_limit: Option<i64>,
    rpm_limit: Option<i64>,
    budget_duration: Option<String>,
    allowed_models: Option<Vec<String>>,
}

impl TeamMemberBudgetPatch {
    pub fn from_value(
        value: &JsonData,
        settings: &BudgetResetSettings,
        clocks: ResetClocks<'_>,
        database: &TimeZoneDatabase,
    ) -> Result<Self, TeamContractError> {
        let input: TeamMemberPatchInput = decode_request(value)?;
        let identity = team_identity(input.user_id, input.user_email)?;
        let duration =
            budget_duration_error(input.budget_duration.as_deref(), settings, clocks, database);
        if let Some(message) = duration {
            return Err(TeamContractError::Validation { message });
        }
        reject_both_identifiers(&identity)?;
        let supplied_fields: BTreeSet<String> = object(value)?.keys().cloned().collect();
        Ok(Self {
            reference: TeamMemberRef::from(identity),
            max_budget_in_team: input.max_budget_in_team,
            tpm_limit: input.tpm_limit,
            rpm_limit: input.rpm_limit,
            budget_duration: input.budget_duration,
            allowed_models: input.allowed_models,
            supplied_fields,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BulkTeamMemberDeleteRequest {
    pub members: Vec<TeamMemberRef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkMembersInput {
    members: Vec<JsonData>,
}

impl BulkTeamMemberDeleteRequest {
    pub fn from_value(value: &JsonData) -> Result<Self, TeamContractError> {
        let input: BulkMembersInput = decode_request(value)?;
        check_member_count(input.members.len(), MAX_BULK_TEAM_MEMBER_DELETES)?;
        let mut members = Vec::with_capacity(input.members.len());
        for row in &input.members {
            members.push(TeamMemberRef::from_value(row)?);
        }
        Ok(Self { members })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BulkBudgetUpdateRequest {
    pub members: Vec<TeamMemberBudgetPatch>,
}

impl BulkBudgetUpdateRequest {
    pub fn from_value(
        value: &JsonData,
        settings: &BudgetResetSettings,
        clocks: ResetClocks<'_>,
        database: &TimeZoneDatabase,
    ) -> Result<Self, TeamContractError> {
        let input: BulkMembersInput = decode_request(value)?;
        check_member_count(input.members.len(), MAX_BULK_BUDGET_UPDATES)?;
        input
            .members
            .iter()
            .map(|member| TeamMemberBudgetPatch::from_value(member, settings, clocks, database))
            .collect::<Result<Vec<TeamMemberBudgetPatch>, TeamContractError>>()
            .map(|members| Self { members })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMemberDeleteResult {
    pub user_id: Option<String>,
    pub user_email: Option<String>,
    pub success: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMemberBudgetUpdateResult {
    pub user_id: Option<String>,
    pub user_email: Option<String>,
    pub success: bool,
    pub error: Option<String>,
    pub budget_id: Option<String>,
    pub max_budget: Option<Amount>,
    pub max_budget_source: Option<BudgetSource>,
    pub tpm_limit: Option<i64>,
    pub rpm_limit: Option<i64>,
    pub budget_duration: Option<String>,
    pub allowed_models: Option<Vec<String>>,
}

pub type BulkTeamMemberDeleteResponse = ResourceResponse<Vec<TeamMemberDeleteResult>>;

pub type BulkBudgetUpdateResponse = ResourceResponse<Vec<TeamMemberBudgetUpdateResult>>;
