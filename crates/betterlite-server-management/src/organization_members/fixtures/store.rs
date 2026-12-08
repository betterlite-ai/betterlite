use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::{JsonData, OrganizationMembership};
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use rust_decimal::Decimal;

use crate::organization_members::error::MemberStoreError;
use crate::organization_members::store::{
    DeletedMembership, MembershipField, OrganizationMemberStore,
};

use super::memory::{MemoryMemberStore, Tables, lock};
use super::seed::MemberFault;

// the one membership row a port call names, if the fixture has it
fn membership_index(tables: &Tables, user_id: &str, organization_id: &str) -> Option<usize> {
    tables
        .memberships
        .iter()
        .position(|row| row.user_id == user_id && row.organization_id == organization_id)
}

// the row a write names, or the failure the database answers when its statement changes nothing
fn membership_mut<'tables>(
    tables: &'tables mut Tables,
    user_id: &str,
    organization_id: &str,
) -> Result<&'tables mut OrganizationMembership, MemberStoreError> {
    tables
        .memberships
        .iter_mut()
        .find(|row| row.user_id == user_id && row.organization_id == organization_id)
        .ok_or(MemberStoreError::MissingRow)
}

#[async_trait]
impl OrganizationMemberStore for MemoryMemberStore {
    async fn organization_exists(&self, organization_id: &str) -> Result<bool, MemberStoreError> {
        let tables = lock(&self.tables);
        Ok(tables
            .organizations
            .iter()
            .any(|known| known == organization_id))
    }

    async fn find_user_by_id(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, MemberStoreError> {
        let tables = lock(&self.tables);
        Ok(tables
            .users
            .iter()
            .find(|user| user.user_id == user_id)
            .cloned())
    }

    async fn find_users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberStoreError> {
        if matches!(self.fault, MemberFault::EmailLookupError) {
            return Err(MemberStoreError::Unavailable);
        }
        let tables = lock(&self.tables);
        let mut rows = Vec::new();
        for user in &tables.users {
            if user.user_email.as_deref() == Some(email) {
                rows.push(user.clone());
            }
        }
        drop(tables);
        Ok(rows)
    }

    async fn insert_user(
        &self,
        fields: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberStoreError> {
        if matches!(self.fault, MemberFault::InsertReturnsNone) {
            return Ok(None);
        }
        let document = serde_json::to_value(JsonData::Object(fields.clone()))
            .map_err(MemberStoreError::Row)?;
        let mut user: LiteLLMUserTable =
            serde_json::from_value(document).map_err(MemberStoreError::Row)?;
        // the columns the database fills when insert_data leaves them out
        user.metadata.get_or_insert_with(Payload::default);
        user.created_at = Some(self.created_at);
        user.updated_at = Some(self.updated_at);
        let mut tables = lock(&self.tables);
        // insert_data upserts: an existing row is returned unchanged
        let existing = tables
            .users
            .iter()
            .find(|row| row.user_id == user.user_id)
            .cloned();
        if let Some(existing) = existing {
            drop(tables);
            return Ok(Some(existing));
        }
        tables.users.push(user.clone());
        drop(tables);
        Ok(Some(user))
    }

    async fn create_membership(
        &self,
        organization_id: &str,
        user_id: &str,
        role: &str,
    ) -> Result<OrganizationMembership, MemberStoreError> {
        let mut tables = lock(&self.tables);
        if membership_index(&tables, user_id, organization_id).is_some() {
            return Err(MemberStoreError::Duplicate);
        }
        let row = OrganizationMembership {
            user_id: user_id.to_owned(),
            organization_id: organization_id.to_owned(),
            user_role: Some(role.to_owned()),
            spend: Decimal::ZERO,
            budget_id: None,
            created_at: self.created_at,
            updated_at: self.updated_at,
            user: None,
            litellm_budget_table: None,
            user_email: None,
        };
        tables.memberships.push(row.clone());
        drop(tables);
        Ok(row)
    }

    async fn find_membership(
        &self,
        user_id: &str,
        organization_id: &str,
        with_budget: bool,
    ) -> Result<Option<OrganizationMembership>, MemberStoreError> {
        if matches!(self.fault, MemberFault::MembershipLookupError) {
            return Err(MemberStoreError::Unavailable);
        }
        if matches!(self.fault, MemberFault::FinalReadMissing) && with_budget {
            return Ok(None);
        }
        let tables = lock(&self.tables);
        let Some(row) = tables
            .memberships
            .iter()
            .find(|row| row.user_id == user_id && row.organization_id == organization_id)
        else {
            return Ok(None);
        };
        let mut found = row.clone();
        if with_budget {
            found.litellm_budget_table = found.budget_id.as_deref().and_then(|budget_id| {
                tables
                    .budgets
                    .iter()
                    .find(|budget| budget.budget_id.as_deref() == Some(budget_id))
                    .cloned()
            });
        }
        drop(tables);
        Ok(Some(found))
    }

    async fn user_role(&self, user_id: &str) -> Result<Option<String>, MemberStoreError> {
        let tables = lock(&self.tables);
        let role = tables
            .users
            .iter()
            .find(|user| user.user_id == user_id)
            .and_then(|user| user.user_role.clone());
        drop(tables);
        Ok(role)
    }

    async fn update_membership(
        &self,
        user_id: &str,
        organization_id: &str,
        field: MembershipField,
        value: &str,
    ) -> Result<(), MemberStoreError> {
        let mut tables = lock(&self.tables);
        let row = membership_mut(&mut tables, user_id, organization_id)?;
        match field {
            MembershipField::Role => row.user_role = Some(value.to_owned()),
            MembershipField::Budget => row.budget_id = Some(value.to_owned()),
        }
        row.updated_at = self.updated_at;
        drop(tables);
        Ok(())
    }

    async fn delete_membership(
        &self,
        user_id: &str,
        organization_id: &str,
    ) -> Result<Option<DeletedMembership>, MemberStoreError> {
        let mut tables = lock(&self.tables);
        let Some(position) = membership_index(&tables, user_id, organization_id) else {
            return Ok(None);
        };
        let removed = tables.memberships.remove(position);
        drop(tables);
        Ok(Some(DeletedMembership {
            user_id: removed.user_id,
            organization_id: removed.organization_id,
            user_role: removed.user_role,
            spend: removed.spend,
            budget_id: removed.budget_id,
            created_at: removed.created_at,
            updated_at: removed.updated_at,
            user: None,
            organization: None,
            litellm_budget_table: None,
        }))
    }
}
