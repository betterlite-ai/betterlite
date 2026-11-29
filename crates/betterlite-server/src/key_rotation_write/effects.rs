use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use chrono::{DateTime, Utc};
use tokio_util::task::TaskTracker;

use crate::access_group_sync::key::KeyAccessGroupUpdate;
use crate::audit_events::identity::CallerIdentity;
use crate::key_events::types::{KeyEventCaller, RotatedEvent};
use crate::key_fields::policy::PolicyRequestBody;
use crate::key_fields::regenerate::RegenerateKeyRequest;
use crate::key_fields::update::UpdateKeyRequest;
use crate::key_patch_fields::Row;

use super::error::RotationError;
use super::service::RotationTime;

// every step of _execute_virtual_key_regeneration that leaves the function: guards, policy,
// persistence, cache invalidation, group sync and the rotated event. The order they run in is
// the service's; each implementation answers for one dependency.
#[async_trait]
pub trait RotationEffects: Send + Sync {
    async fn organization(&self, organization_id: &str) -> Result<(), RotationError>;
    async fn output_token_estimates(
        &self,
        data: &RegenerateKeyRequest,
        existing_metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), RotationError>;
    async fn batch_limits(
        &self,
        data: &RegenerateKeyRequest,
        existing_metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), RotationError>;
    async fn end_user_budget(
        &self,
        requested: Option<&str>,
        existing: Option<&str>,
    ) -> Result<(), RotationError>;
    async fn update_hook(&self, request: &UpdateKeyRequest) -> Result<(), RotationError>;
    async fn prepare(
        &self,
        request: &UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
        time: &RotationTime<'_>,
    ) -> Result<Row, RotationError>;
    fn validate_alias(&self, alias: Option<&str>) -> Result<(), RotationError>;
    async fn unified_policy(
        &self,
        existing: &LiteLLMVerificationToken,
        patch: &Row,
        body: PolicyRequestBody,
    ) -> Result<(), RotationError>;

    // _handle_update_object_permission mutates the patch and answers the new permission id
    async fn object_permission(
        &self,
        patch: &mut Row,
        existing_id: Option<&str>,
    ) -> Result<Option<String>, RotationError>;

    // get_jwt_key_mapping_cache_keys_for_token, snapshotted before the token update
    async fn jwt_mapping_keys(&self, old_hash: &str) -> Result<Vec<String>, RotationError>;
    async fn archive(
        &self,
        old: &LiteLLMVerificationToken,
        caller: &CallerIdentity,
        changed_by: Option<&str>,
    ) -> Result<(), RotationError>;

    // the deprecated overlap upsert; the service warns and continues when this fails
    async fn deprecated(
        &self,
        old_hash: &str,
        new_hash: &str,
        revoke_at: DateTime<Utc>,
    ) -> Result<(), RotationError>;
    async fn update_token(
        &self,
        old_hash: &str,
        data: &BTreeMap<String, JsonData>,
    ) -> Result<Option<BTreeMap<String, JsonData>>, RotationError>;
    async fn invalidate_permissions(&self, ids: [Option<String>; 2]);
    async fn delete_key_cache(&self, hashed_key: &str);
    async fn evict_mappings(&self, keys: &[String]);
    async fn sync_groups(
        &self,
        previous: &str,
        new: &str,
        update: Option<KeyAccessGroupUpdate<'_>>,
        existing: Option<&[String]>,
    ) -> Result<(), RotationError>;

    // asyncio.create_task(async_key_rotated_hook(...)): queues and returns, so a delivery
    // failure is logged by the supervised task and never reaches the caller
    fn queue_rotated(&self, event: RotatedEvent, caller: KeyEventCaller, changed_by: Option<&str>);
}

// the owned half of the rotated hook, so the queued task holds no borrow of the request
#[async_trait]
pub trait RotatedDelivery: Send + Sync {
    async fn deliver(
        self: Arc<Self>,
        event: RotatedEvent,
        caller: KeyEventCaller,
        changed_by: Option<String>,
    );
}

pub trait RotationEvents: Send + Sync {
    fn schedule_rotated(
        &self,
        event: RotatedEvent,
        caller: KeyEventCaller,
        changed_by: Option<&str>,
    );
}

// a tracker drains at shutdown like the audit callbacks, and delivery runs inside it, never inline
pub struct SupervisedRotationEvents<'tasks> {
    pub tasks: &'tasks TaskTracker,
    pub delivery: Arc<dyn RotatedDelivery>,
}

impl RotationEvents for SupervisedRotationEvents<'_> {
    fn schedule_rotated(
        &self,
        event: RotatedEvent,
        caller: KeyEventCaller,
        changed_by: Option<&str>,
    ) {
        let delivery = Arc::clone(&self.delivery);
        let changed_by = changed_by.map(str::to_owned);
        self.tasks.spawn(async move {
            delivery.deliver(event, caller, changed_by).await;
        });
    }
}
