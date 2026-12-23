use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::team::TeamFields;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use crate::key_persistence::Row;
use crate::key_persistence::input::GenerateKeyInput;
use betterlite_server_base::key_fields::request::GenerateKeyRequest;
use betterlite_server_management::key_events::types::{GeneratedEvent, KeyEventCaller};
use betterlite_server_management::key_limit_policy::request::KeyLimitRequest;

use super::error::KeyCreateError;

// LiteLLM_BudgetTable(soft_budget=..., model_max_budget=data.model_max_budget or {}), before the created_by stamp
pub struct SoftBudget<'budget> {
    pub soft_budget: Decimal,
    pub model_max_budget: &'budget BTreeMap<String, JsonData>,
    pub created_by: Option<&'budget str>,
}

// every collaborator _common_key_generation_helper reaches outside the process; the order they run in is the service's
#[async_trait]
pub trait KeyCreateEffects: Send + Sync {
    fn has_database(&self) -> bool;
    async fn end_user_budget(&self, requested: Option<&str>) -> Result<(), KeyCreateError>;
    async fn output_token_estimates(&self, data: &GenerateKeyRequest)
    -> Result<(), KeyCreateError>;
    async fn batch_limits(&self, data: &GenerateKeyRequest) -> Result<(), KeyCreateError>;
    async fn service_account_team(&self) -> Result<(), KeyCreateError>;
    async fn custom_policy(&self, data: &GenerateKeyRequest) -> Result<(), KeyCreateError>;
    async fn create_soft_budget(
        &self,
        budget: SoftBudget<'_>,
    ) -> Result<Option<String>, KeyCreateError>;
    async fn validate_resources(
        &self,
        permission: Option<&mut JsonData>,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
    ) -> Result<(), KeyCreateError>;
    async fn set_object_permission(
        &self,
        fields: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), KeyCreateError>;
    async fn unique_alias(&self, alias: Option<&str>) -> Result<(), KeyCreateError>;
    async fn validate_org_assignment(
        &self,
        caller_user_id: Option<&str>,
        organization_id: &str,
    ) -> Result<(), KeyCreateError>;
    async fn load_organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTable>, KeyCreateError>;
    async fn org_limits(
        &self,
        organization: &OrganizationTable,
        request: &KeyLimitRequest,
    ) -> Result<(), KeyCreateError>;
    async fn persist(&self, input: &GenerateKeyInput) -> Result<Row, KeyCreateError>;
}

// the owned half of async_key_generated_hook, so the queued task holds no borrow of the request
#[async_trait]
pub trait GeneratedDelivery: Send + Sync {
    async fn deliver(
        self: Arc<Self>,
        event: GeneratedEvent,
        caller: KeyEventCaller,
        changed_by: Option<String>,
    );
}

pub trait CreateEvents: Send + Sync {
    fn schedule_generated(
        &self,
        event: GeneratedEvent,
        caller: KeyEventCaller,
        changed_by: Option<&str>,
    );
}

// a tracker drains at shutdown like the audit callbacks, and delivery runs inside it, never inline
pub struct SupervisedCreateEvents<'tasks> {
    pub tasks: &'tasks TaskTracker,
    pub delivery: Arc<dyn GeneratedDelivery>,
}

impl CreateEvents for SupervisedCreateEvents<'_> {
    fn schedule_generated(
        &self,
        event: GeneratedEvent,
        caller: KeyEventCaller,
        changed_by: Option<&str>,
    ) {
        let delivery = Arc::clone(&self.delivery);
        let changed_by_owner = changed_by.map(str::to_owned);
        self.tasks.spawn(async move {
            delivery.deliver(event, caller, changed_by_owner).await;
        });
    }
}
