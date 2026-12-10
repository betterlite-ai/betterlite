use async_trait::async_trait;
use betterlite_models::model_registration::JsonObject;
use thiserror::Error;

use crate::access_group_models::ModelSyncError;
use crate::model_allowlist_rename::ModelAllowlistError;
use crate::model_effective_fields::error::ModelFieldError;
use crate::model_team_assignment::types::StoredDeployment;

// Whether B378's member auto-router policy granted the write; the marker answers True for a member grant alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberGrant {
    MemberAutoRouter,
    Standard,
}

// What the write leaves in model_info.member_auto_router; Unchanged is the None the marker answers with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberMarker {
    Set,
    Cleared,
    Unchanged,
}

impl MemberMarker {
    #[must_use]
    pub const fn value(self) -> Option<bool> {
        match self {
            Self::Set => Some(true),
            Self::Cleared => Some(false),
            Self::Unchanged => None,
        }
    }
}

// The three B1213 checks patch_model runs on the patch: the credential lookup, the strategy guard and the marker.
#[async_trait]
pub trait PatchPolicy: Send + Sync {
    async fn check_credential_name(
        &self,
        incoming: Option<&JsonObject>,
        existing: Option<&JsonObject>,
    ) -> Result<(), ModelFieldError>;

    fn check_strategy(
        &self,
        incoming: Option<&JsonObject>,
        existing: Option<&JsonObject>,
    ) -> Result<(), ModelFieldError>;

    fn member_marker(
        &self,
        incoming: Option<&JsonObject>,
        existing: &StoredDeployment,
        grant: MemberGrant,
    ) -> MemberMarker;
}

// The rename the row write made: the id that changed and the names it moved between.
#[derive(Debug, Clone, Copy)]
pub struct RenameRequest<'rename> {
    pub model_id: &'rename str,
    pub old_name: &'rename str,
    pub new_name: &'rename str,
}

#[derive(Debug, Error)]
pub enum RenameSyncError {
    #[error(transparent)]
    Groups(#[from] ModelSyncError),
    #[error(transparent)]
    Allowlists(#[from] ModelAllowlistError),
}

// sync_access_groups_for_renamed_model then sync_model_allowlists_for_renamed_model, in that order.
#[async_trait]
pub trait RenameSync: Send + Sync {
    async fn renamed(&self, request: &RenameRequest<'_>) -> Result<(), RenameSyncError>;
}

// create_object_audit_log's arguments, already encoded as the two JSON strings LiteLLM dumps.
pub struct PatchAuditEntry {
    pub model_id: String,
    pub before_value: String,
    pub after_value: String,
    pub litellm_changed_by: Option<String>,
}

// asyncio.create_task(create_object_audit_log(...)): the write is scheduled and never awaited by the request.
pub trait PatchAudit: Send + Sync {
    fn schedule(&self, entry: PatchAuditEntry);
}
