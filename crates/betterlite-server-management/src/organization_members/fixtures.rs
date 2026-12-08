mod access;
mod budget;
mod store;

use std::sync::{Mutex, MutexGuard};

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

struct Tables {
    organizations: Vec<String>,
    users: Vec<LiteLLMUserTable>,
    memberships: Vec<OrganizationMembership>,
    budgets: Vec<LiteLLMBudgetTable>,
}

pub struct MemoryMemberStore {
    tables: Mutex<Tables>,
    faults: MemberFaults,
    created_at: Timestamp,
    updated_at: Timestamp,
}

fn lock(tables: &Mutex<Tables>) -> MutexGuard<'_, Tables> {
    match tables.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn fixed_stamp(text: &str) -> Result<Timestamp, MemberStoreError> {
    serde_json::from_str(&format!("\"{text}\"")).map_err(MemberStoreError::Row)
}

impl MemoryMemberStore {
    pub fn seeded(seed: &MemberSeed, faults: MemberFaults) -> Result<Self, MemberStoreError> {
        let created_at = fixed_stamp(CREATED_AT)?;
        let updated_at = fixed_stamp(UPDATED_AT)?;
        let memberships = seed
            .memberships
            .iter()
            .map(|member| member.row(created_at, updated_at))
            .collect();
        Ok(Self {
            tables: Mutex::new(Tables {
                organizations: seed.organizations.clone(),
                users: seed.users.clone(),
                memberships,
                budgets: seed.budgets.clone(),
            }),
            faults,
            created_at,
            updated_at,
        })
    }

    pub fn snapshot(&self) -> MemberSnapshot {
        let tables = lock(&self.tables);
        MemberSnapshot {
            users: tables.users.clone(),
            memberships: tables.memberships.clone(),
            budgets: tables.budgets.clone(),
        }
    }
}

impl MembershipSeed {
    fn row(&self, created_at: Timestamp, updated_at: Timestamp) -> OrganizationMembership {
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

// the rows left after a call, which several cases prove unchanged or half-written
#[derive(Debug, Clone, Default)]
pub struct MemberSnapshot {
    pub users: Vec<LiteLLMUserTable>,
    pub memberships: Vec<OrganizationMembership>,
    pub budgets: Vec<LiteLLMBudgetTable>,
}
