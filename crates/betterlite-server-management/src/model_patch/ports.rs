use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_repository::config::ConfigError;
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

// The general_settings row B8372's startup override reads: the row, none, or the read's error.
pub type StoredGeneralSettings = Result<Option<JsonData>, ConfigError>;

// B8372's resolution after YAML and STORE_MODEL_IN_DB: only a stored true, or the text "true" in any case, turns storage on.
#[must_use]
pub fn storage_enabled(configured: bool, stored: Option<&StoredGeneralSettings>) -> bool {
    if configured {
        return true;
    }
    let Some(row) = stored else {
        return false;
    };
    match row {
        Ok(Some(JsonData::Object(fields))) => {
            // LiteLLM's `is True or .lower() == "true"`, so other strings, numbers and lists never enable storage.
            let enabled = match fields.get("store_model_in_db") {
                Some(JsonData::Bool(flag)) => *flag,
                Some(JsonData::String(text)) => {
                    // ast-grep-ignore: no-python-habits - LiteLLM's DB override is _db_val.lower() == "true", and betterlite_env::flag would also take 1, yes and on
                    text.eq_ignore_ascii_case("true")
                }
                Some(
                    JsonData::Null | JsonData::Number(_) | JsonData::Array(_) | JsonData::Object(_),
                )
                | None => false,
            };
            if enabled {
                tracing::info!("store_model_in_db=True loaded from DB, overriding config/env");
            }
            enabled
        }
        Ok(_) => false,
        Err(error) => {
            tracing::debug!("Failed to check DB for store_model_in_db: {error}");
            false
        }
    }
}
