use super::ports::Recording;
use crate::access_group_sync::key::KeyAccessGroupUpdate;
use crate::key_events::types::{KeyEventCaller, UpdatedEvent};
use crate::key_patch_fields::Row;
use crate::key_update_write::effects::UpdateEffects;
use crate::key_update_write::error::UpdateError;
use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::KeyUpdateResult;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use secrecy::{ExposeSecret as _, SecretString};

#[derive(Default, Clone, Copy)]
pub(crate) enum ResponseMode {
    #[default]
    Normal,
    AbsentData,
    Null,
}

pub(crate) struct Observed<'deps> {
    pub(crate) native: &'deps dyn UpdateEffects,
    pub(crate) recording: &'deps Recording,
    pub(crate) mode: ResponseMode,
}

#[async_trait]
impl UpdateEffects for Observed<'_> {
    async fn prepare(
        &self,
        request: &UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
    ) -> Result<Row, UpdateError> {
        self.recording
            .calls
            .lock()
            .unwrap()
            .push(String::from("prepare:"));
        self.native.prepare(request, existing).await
    }
    fn registry(&self) -> &[&MCPServer] {
        self.native.registry()
    }
    async fn write(
        &self,
        key: &SecretString,
        patch: &Row,
    ) -> Result<Option<KeyUpdateResult>, UpdateError> {
        self.recording
            .calls
            .lock()
            .unwrap()
            .push(format!("write:{}", key.expose_secret()));
        let response = self.native.write(key, patch).await?;
        match self.mode {
            ResponseMode::Normal => Ok(response),
            ResponseMode::Null => Ok(None),
            ResponseMode::AbsentData => Ok(response.map(|mut result| {
                result.stored = None;
                result.data = None;
                result
            })),
        }
    }
    async fn evict_permissions(&self, ids: [Option<&str>; 2]) {
        self.recording
            .calls
            .lock()
            .unwrap()
            .push(format!("permissions:{ids:?}"));
        self.native.evict_permissions(ids).await;
    }
    async fn evict_key(&self, hashed: &str) {
        self.recording
            .calls
            .lock()
            .unwrap()
            .push(format!("key:{hashed}"));
        self.native.evict_key(hashed).await;
    }
    async fn sync(
        &self,
        hashed: &str,
        update: KeyAccessGroupUpdate<'_>,
        existing: Option<&[String]>,
    ) -> Result<(), UpdateError> {
        self.recording
            .calls
            .lock()
            .unwrap()
            .push(format!("sync:{hashed}"));
        self.native.sync(hashed, update, existing).await
    }
    fn schedule(&self, event: UpdatedEvent, caller: KeyEventCaller, changed_by: Option<&str>) {
        self.native.schedule(event, caller, changed_by);
    }
}
