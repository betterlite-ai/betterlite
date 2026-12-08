use std::sync::{Mutex, MutexGuard};

use betterlite_db::budget_permission_rows::{
    LiteLLMBudgetTable, OrganizationMembership, Timestamp,
};
use betterlite_db::identity_rows::user::LiteLLMUserTable;

use crate::organization_members::error::MemberStoreError;

use super::seed::{MemberFault, MemberSeed, fixed_stamp};

pub(super) struct Tables {
    pub(super) organizations: Vec<String>,
    pub(super) users: Vec<LiteLLMUserTable>,
    pub(super) memberships: Vec<OrganizationMembership>,
    pub(super) budgets: Vec<LiteLLMBudgetTable>,
}

pub struct MemoryMemberStore {
    pub(super) tables: Mutex<Tables>,
    pub(super) fault: MemberFault,
    pub(super) created_at: Timestamp,
    pub(super) updated_at: Timestamp,
}

pub(super) fn lock(tables: &Mutex<Tables>) -> MutexGuard<'_, Tables> {
    match tables.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl MemoryMemberStore {
    pub fn seeded(seed: &MemberSeed, fault: MemberFault) -> Result<Self, MemberStoreError> {
        let created_at = fixed_stamp(super::seed::CREATED_AT)?;
        let updated_at = fixed_stamp(super::seed::UPDATED_AT)?;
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
            fault,
            created_at,
            updated_at,
        })
    }

    #[must_use]
    pub fn snapshot(&self) -> MemberSnapshot {
        let tables = lock(&self.tables);
        MemberSnapshot {
            users: tables.users.clone(),
            memberships: tables.memberships.clone(),
            budgets: tables.budgets.clone(),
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
