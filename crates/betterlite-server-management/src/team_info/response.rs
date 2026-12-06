pub mod table;

use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::membership::{Counter, LiteLLMTeamMembership, MembershipBudget};
use serde::{Serialize, Serializer};

// LiteLLM declares both counters as floats, so an integral spend keeps its trailing .0 in the JSON.
fn counter_float<S>(counter: &Counter, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    rust_decimal::serde::float_option::serialize(&counter.0, serializer)
}

use self::table::TeamInfoTeamTable;

// LiteLLM's TeamMemberBudgetSource: the three spellings the response field carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum MemberBudgetSource {
    #[serde(rename = "team_default")]
    TeamDefault,
    #[serde(rename = "custom")]
    Custom,
    #[serde(rename = "none")]
    NoBudget,
}

// B10151's two decisions, kept behind a port because betterlite-server-spend depends on this crate.
pub trait TeamBudgetPolicy: Send + Sync {
    fn default_budget_id<'metadata>(
        &self,
        metadata: Option<&'metadata BTreeMap<String, JsonData>>,
    ) -> Option<&'metadata str>;

    fn member_budget_source(
        &self,
        budget_id: Option<&str>,
        default_budget_id: Option<&str>,
    ) -> MemberBudgetSource;
}

#[derive(Debug, Clone, Serialize)]
pub struct TeamInfoMembership {
    pub user_id: String,
    pub team_id: String,
    pub budget_id: Option<String>,
    #[serde(serialize_with = "counter_float")]
    pub spend: Counter,
    #[serde(serialize_with = "counter_float")]
    pub total_spend: Counter,
    pub litellm_budget_table: Option<MembershipBudget>,
    pub budget_source: MemberBudgetSource,
}

impl TeamInfoMembership {
    #[must_use]
    pub fn from_membership(
        membership: LiteLLMTeamMembership,
        budget_source: MemberBudgetSource,
    ) -> Self {
        Self {
            user_id: membership.user_id,
            team_id: membership.team_id,
            budget_id: membership.budget_id,
            spend: membership.spend,
            total_spend: membership.total_spend,
            litellm_budget_table: membership.litellm_budget_table,
            budget_source,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TeamInfoResponse {
    pub team_id: String,
    pub team_info: TeamInfoTeamTable,
    pub keys: Vec<LiteLLMVerificationToken>,
    pub team_memberships: Vec<TeamInfoMembership>,
}
