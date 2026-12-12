pub mod table;

use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::membership::{LiteLLMTeamMembership, MembershipBudget};
use betterlite_server_base::audit_events::record::timestamp_text;
use rust_decimal::Decimal;
use serde::ser::Error as _;
use serde::{Serialize, Serializer};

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
    #[serde(serialize_with = "rust_decimal::serde::float_option::serialize")]
    pub spend: Option<Decimal>,
    #[serde(serialize_with = "rust_decimal::serde::float_option::serialize")]
    pub total_spend: Option<Decimal>,
    #[serde(serialize_with = "serialize_membership_budget")]
    pub litellm_budget_table: Option<MembershipBudget>,
    pub budget_source: MemberBudgetSource,
}

// pydantic writes a UTC datetime with a trailing Z, where a stored TIMESTAMP column serializes without a zone
pub fn serialize_membership_budget<S>(
    budget: &Option<MembershipBudget>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let Some(present) = budget else {
        return serializer.serialize_none();
    };
    let encoded = serde_json::to_value(present).map_err(S::Error::custom)?;
    let JsonData::Object(mut fields) =
        serde_json::from_value::<JsonData>(encoded).map_err(S::Error::custom)?
    else {
        return Err(S::Error::custom(
            "the membership budget is not a JSON object",
        ));
    };
    let expiry = match present {
        MembershipBudget::Full(row) => row.budget.temp_budget_expiry,
        MembershipBudget::Base(row) => row.temp_budget_expiry,
    };
    fields.insert(
        "temp_budget_expiry".to_owned(),
        match expiry {
            Some(time) => JsonData::String(pydantic_timestamp(time)),
            None => JsonData::Null,
        },
    );
    if let MembershipBudget::Full(row) = present {
        fields.insert(
            "budget_reset_at".to_owned(),
            match row.budget_reset_at {
                Some(time) => JsonData::String(pydantic_timestamp(time)),
                None => JsonData::Null,
            },
        );
        fields.insert(
            "created_at".to_owned(),
            JsonData::String(pydantic_timestamp(row.created_at)),
        );
    }
    JsonData::Object(fields).serialize(serializer)
}

fn pydantic_timestamp(timestamp: Timestamp) -> String {
    match timestamp {
        Timestamp::Aware(time) => timestamp_text(time, "Z"),
        Timestamp::Naive(time) => timestamp_text(time.and_utc().fixed_offset(), "Z"),
    }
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
            spend: membership.spend.0,
            total_spend: membership.total_spend.0,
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
