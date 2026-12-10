use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::KeyUpdateResult;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use super::error::UpdateError;
use crate::access_group_sync::key::KeyAccessGroupUpdate;
use crate::key_events::types::{KeyEventCaller, UpdatedEvent};
use crate::key_patch_fields::Row;

#[async_trait]
pub trait UpdateEffects: Send + Sync {
    async fn prepare(
        &self,
        request: &UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
    ) -> Result<Row, UpdateError>;
    fn registry(&self) -> &[&MCPServer];
    async fn write(
        &self,
        key: &SecretString,
        patch: &Row,
    ) -> Result<Option<KeyUpdateResult>, UpdateError>;
    async fn evict_permissions(&self, ids: [Option<&str>; 2]);
    async fn evict_key(&self, hashed: &str);
    async fn sync(
        &self,
        hashed: &str,
        update: KeyAccessGroupUpdate<'_>,
        existing: Option<&[String]>,
    ) -> Result<(), UpdateError>;
    fn schedule(&self, event: UpdatedEvent, caller: KeyEventCaller, changed_by: Option<&str>);
}

#[async_trait]
pub trait UpdatedDelivery: Send + Sync {
    async fn deliver(
        self: Arc<Self>,
        event: UpdatedEvent,
        caller: KeyEventCaller,
        changed_by: Option<String>,
    );
}

pub trait UpdateEvents: Send + Sync {
    fn schedule(&self, event: UpdatedEvent, caller: KeyEventCaller, changed_by: Option<&str>);
}

pub struct SupervisedUpdateEvents<'tasks> {
    pub tasks: &'tasks TaskTracker,
    pub delivery: Arc<dyn UpdatedDelivery>,
}

impl UpdateEvents for SupervisedUpdateEvents<'_> {
    fn schedule(&self, event: UpdatedEvent, caller: KeyEventCaller, changed_by: Option<&str>) {
        let delivery = Arc::clone(&self.delivery);
        let changed_by_owner = changed_by.map(str::to_owned);
        self.tasks.spawn(async move {
            delivery.deliver(event, caller, changed_by_owner).await;
        });
    }
}
