use betterlite_db::budget_permission_rows::{
    LiteLLMBudgetTable, OrganizationMembership, Timestamp,
};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::organization_members::error::MemberStoreError;

pub const CREATED_AT: &str = "2026-01-01T00:00:00";
pub const UPDATED_AT: &str = "2026-01-01T00:00:01";

// the rows a case states, as the four tables would hold them
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberSeed {
    #[serde(default)]
    pub organizations: Vec<String>,
    #[serde(default)]
    pub users: Vec<LiteLLMUserTable>,
    #[serde(default)]
    pub memberships: Vec<MembershipSeed>,
    #[serde(default)]
    pub budgets: Vec<LiteLLMBudgetTable>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MembershipSeed {
    pub user_id: String,
    pub organization_id: String,
    #[serde(default)]
    pub user_role: Option<String>,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision")]
    pub spend: Decimal,
    #[serde(default)]
    pub budget_id: Option<String>,
}

// the writes a case makes raise before touching any row
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberFaults {
    #[serde(default)]
    pub email_lookup_error: bool,
    #[serde(default)]
    pub membership_lookup_error: bool,
    #[serde(default)]
    pub insert_returns_none: bool,
    #[serde(default)]
    pub final_read_missing: bool,
}

pub(super) fn fixed_stamp(text: &str) -> Result<Timestamp, MemberStoreError> {
    serde_json::from_str(&format!("\"{text}\"")).map_err(MemberStoreError::Row)
}

impl MembershipSeed {
    pub(crate) fn row(
        &self,
        created_at: Timestamp,
        updated_at: Timestamp,
    ) -> OrganizationMembership {
        OrganizationMembership {
            user_id: self.user_id.clone(),
            organization_id: self.organization_id.clone(),
            user_role: self.user_role.clone(),
            spend: self.spend,
            budget_id: self.budget_id.clone(),
            created_at,
            updated_at,
            user: None,
            litellm_budget_table: None,
            user_email: None,
        }
    }
}
