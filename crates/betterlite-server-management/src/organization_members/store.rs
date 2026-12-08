use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::{
    JsonData, LiteLLMBudgetTable, OrganizationMembership, Timestamp,
};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::organization_members::error::MemberStoreError;

pub mod postgres;

// Prisma's delete returns the removed row with its unloaded relations as nulls.
#[derive(Debug, Clone, Serialize)]
pub struct DeletedMembership {
    pub user_id: String,
    pub organization_id: String,
    pub user_role: Option<String>,
    #[serde(serialize_with = "rust_decimal::serde::float::serialize")]
    pub spend: Decimal,
    pub budget_id: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub user: Option<JsonData>,
    pub organization: Option<JsonData>,
    pub litellm_budget_table: Option<LiteLLMBudgetTable>,
}

// Every table read the five owned functions make, in the order they make them.
#[async_trait]
pub trait OrganizationMemberStore: Send + Sync {
    async fn organization_exists(&self, organization_id: &str) -> Result<bool, MemberStoreError>;

    async fn find_user_by_id(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, MemberStoreError>;

    async fn find_users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberStoreError>;

    async fn insert_user(
        &self,
        fields: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberStoreError>;

    async fn create_membership(
        &self,
        organization_id: &str,
        user_id: &str,
        role: &str,
    ) -> Result<OrganizationMembership, MemberStoreError>;

    async fn find_membership(
        &self,
        user_id: &str,
        organization_id: &str,
        with_budget: bool,
    ) -> Result<Option<OrganizationMembership>, MemberStoreError>;

    async fn user_role(&self, user_id: &str) -> Result<Option<String>, MemberStoreError>;

    async fn update_role(
        &self,
        user_id: &str,
        organization_id: &str,
        role: &str,
    ) -> Result<(), MemberStoreError>;

    async fn update_budget_id(
        &self,
        user_id: &str,
        organization_id: &str,
        budget_id: &str,
    ) -> Result<(), MemberStoreError>;

    async fn delete_membership(
        &self,
        user_id: &str,
        organization_id: &str,
    ) -> Result<Option<DeletedMembership>, MemberStoreError>;
}
