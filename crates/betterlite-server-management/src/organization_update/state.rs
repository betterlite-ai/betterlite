use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;

use crate::member_request_contracts::organization::OrganizationTableWithMembers;

use super::error::LegacyError;

// the user_api_key_dict facts both legacy handlers read, resolved from the request principal
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyCaller {
    pub user_id: Option<String>,
    pub user_role: Option<String>,
    pub admin_view: bool,
}

#[async_trait]
pub trait OrganizationAccess: Send + Sync {
    fn caller(&self, principal: &Principal) -> Result<LegacyCaller, LegacyError>;
    async fn verify(
        &self,
        organization_id: &str,
        caller: &LegacyCaller,
        store: &PostgresStore,
    ) -> Result<(), LegacyError>;
}

// B826's handle_nested_budget_structure_in_organization_update_request, behind this handler's port
pub trait NestedBudget: Send + Sync {
    fn flatten(
        &self,
        raw: BTreeMap<String, JsonData>,
    ) -> Result<BTreeMap<String, JsonData>, LegacyError>;
}

// B829's update_budget with the legacy caller; a refusal keeps B829's own response untouched
#[async_trait]
pub trait BudgetWrite: Send + Sync {
    async fn update(
        &self,
        principal: &Principal,
        request: BTreeMap<String, JsonData>,
    ) -> Result<(), LegacyError>;
}

// B724's team delete, B726's membership delete, B722's token rows and B723's organization delete
#[async_trait]
pub trait OrganizationTables: Send + Sync {
    async fn delete_teams(
        &self,
        store: &PostgresStore,
        organization_id: &str,
    ) -> Result<(), LegacyError>;
    async fn delete_memberships(
        &self,
        store: &PostgresStore,
        organization_id: &str,
    ) -> Result<(), LegacyError>;
    async fn read_token_hashes(
        &self,
        stores: &RoutedStores,
        organization_id: &str,
    ) -> Result<Vec<String>, LegacyError>;
    async fn delete_tokens(
        &self,
        stores: &RoutedStores,
        organization_id: &str,
    ) -> Result<(), LegacyError>;
    async fn delete_organization(
        &self,
        store: &PostgresStore,
        organization_id: &str,
    ) -> Result<Option<OrganizationTableWithMembers>, LegacyError>;
}

// B734's delete_cache_key_objects and B878's evict_and_broadcast: both are best effort in the source
#[async_trait]
pub trait KeyCache: Send + Sync {
    async fn delete_key_objects(&self, hashed_tokens: &[String]);
    async fn evict_mapping_keys(&self, cache_keys: &[String]);
}

pub struct OrganizationUpdateState {
    pub database: Option<RoutedStores>,
    pub access: Arc<dyn OrganizationAccess>,
    pub nested_budget: Arc<dyn NestedBudget>,
    pub budget: Arc<dyn BudgetWrite>,
    pub tables: Arc<dyn OrganizationTables>,
    pub jwt: Option<Arc<dyn JwtMappingSource>>,
    pub key_cache: Arc<dyn KeyCache>,
}
