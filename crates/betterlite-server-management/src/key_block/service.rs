use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::audit_events::enums::AuditAction;
use betterlite_server_base::key_fields::shared::hash_token_if_needed;
use betterlite_server_base::team_access::access::OrgRoles;
use betterlite_server_base::team_access::caller::TeamCaller;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret as _, SecretString};
use tracing::warn;

use super::access::{AccessDependencies, check_key_admin_access};
use super::error::KeyBlockError;
use super::ports::{KeyBlockStore, KeyBlockTeams, KeyCacheInvalidation, UpdatedToken};
use super::request::is_valid_api_key;
use crate::key_create_caller::CreateCaller;
use crate::key_events::audit::{KeyAuditEntry, KeyEventAudit};
use crate::key_management::flow::DATABASE_MESSAGE;

// everything the block and unblock handler reads, in the order the source reads it
pub struct BlockDependencies<'deps> {
    pub store: Option<&'deps dyn KeyBlockStore>,
    pub teams: &'deps dyn KeyBlockTeams,
    pub org_roles: Arc<dyn OrgRoles>,
    pub audit: &'deps KeyEventAudit,
    pub invalidation: &'deps dyn KeyCacheInvalidation,
    pub now: DateTime<Utc>,
}

pub struct BlockRequest<'request> {
    pub key: &'request SecretString,
    pub route: &'request str,
    pub litellm_changed_by: Option<&'request str>,
    pub blocked: bool,
}

// block_key and unblock_key: DB check, format, hash, access, second read, audit, update, cache delete
pub async fn set_blocked(
    request: &BlockRequest<'_>,
    caller: &CreateCaller,
    team_caller: &TeamCaller,
    deps: &BlockDependencies<'_>,
) -> Result<Option<UpdatedToken>, KeyBlockError> {
    let Some(store) = deps.store else {
        return Err(KeyBlockError::NoDatabase(String::from(DATABASE_MESSAGE)));
    };
    let plaintext = request.key.expose_secret();
    if !is_valid_api_key(plaintext) {
        return Err(KeyBlockError::InvalidKeyFormat);
    }
    let hashed_token = hash_token_if_needed(plaintext);
    let access = AccessDependencies {
        store,
        teams: deps.teams,
        org_roles: Arc::clone(&deps.org_roles),
    };
    check_key_admin_access(caller, team_caller, &hashed_token, request.route, &access).await?;
    let Some(existing) = store.find(&hashed_token).await? else {
        return Err(KeyBlockError::MissingKey);
    };
    if deps.audit.settings.is_audit_logging_enabled(None) {
        schedule_audit(deps.audit, caller, &hashed_token, &existing, request)?;
    }
    let record = store
        .update_blocked(&hashed_token, request.blocked, deps.now)
        .await?;
    invalidate_cache(deps.invalidation, &hashed_token).await;
    Ok(record)
}

// a failed eviction is logged and the block write still answers with its row
async fn invalidate_cache(invalidation: &dyn KeyCacheInvalidation, hashed_token: &str) {
    if let Err(error) = invalidation.delete_cache_key_object(hashed_token).await {
        warn!(
            subject = hashed_token,
            error = %error,
            "Failed to invalidate cached key entry after block change: {error}"
        );
    }
}

// create_audit_log_for_update before the write; the row dump is the source's model_dump_json text
fn schedule_audit(
    audit: &KeyEventAudit,
    caller: &CreateCaller,
    hashed_token: &str,
    existing: &LiteLLMVerificationToken,
    request: &BlockRequest<'_>,
) -> Result<(), KeyBlockError> {
    let identity = caller.identity();
    let before_value = serde_json::to_string(existing).map_err(KeyBlockError::Encode)?;
    let action = if request.blocked {
        AuditAction::Blocked
    } else {
        AuditAction::Unblocked
    };
    let record = audit.record(KeyAuditEntry {
        action,
        object_id: hashed_token,
        changed_by_api_key: identity.api_key.as_ref(),
        before_value: Some(JsonValue::String(before_value)),
        updated_values: Some(JsonValue::String(String::from("{}"))),
        litellm_changed_by: request.litellm_changed_by,
        caller: &identity,
    })?;
    audit.scheduler.schedule(record);
    Ok(())
}
