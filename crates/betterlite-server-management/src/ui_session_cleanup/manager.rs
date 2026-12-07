use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_auth::resolved_key::factories::{SystemPrincipal, system_principal};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use secrecy::ExposeSecret as _;

use super::CLEANUP_JOB_NAME;
use super::count::{CountError, deleted_token_count};
use super::error::{
    CleanupError, CleanupLockError, ExpiredRowsError, HookError, SessionDeletionError,
};
use super::ports::{
    CleanupClock, DeletedKeyHook, DeletedKeyHookCall, ExpiredSessionKeyRows, SessionCleanupLock,
    SessionDeletion, VerificationTokenDeleter,
};
use crate::key_delete::caller::{DeleteCaller, INTERNAL_JOBS_API_KEY};
use crate::proxy_request_contracts::key::KeyRequest;

// ExpiredUISessionKeyCleanupManager: the prisma client, the auth cache and the optional pod-lock manager become ports
pub struct ExpiredUiSessionCleanupManager<'deps> {
    pub rows: &'deps dyn ExpiredSessionKeyRows,
    pub lock: Option<&'deps dyn SessionCleanupLock>,
    pub deleter: &'deps dyn VerificationTokenDeleter,
    pub hook: &'deps dyn DeletedKeyHook,
    pub clock: &'deps dyn CleanupClock,
    pub batch_size: i64,
}

impl ExpiredUiSessionCleanupManager<'_> {
    // cleanup_expired_keys: one lease, the expired dashboard rows, B777's delete, then B784's hook, and the release in the finally
    pub async fn cleanup_expired_keys(&self) -> Result<i64, CleanupError> {
        let mut lock_acquired = false;
        let count = self.body(&mut lock_acquired).await;
        self.release(lock_acquired).await?;
        Ok(count)
    }

    async fn body(&self, lock_acquired: &mut bool) -> i64 {
        match self.attempt(lock_acquired).await {
            Ok(count) => count,
            Err(error) => {
                if error.is_not_found() {
                    tracing::debug!(
                        error = %error,
                        "expired UI session key cleanup skipped because selected keys were already deleted"
                    );
                } else {
                    tracing::error!(error = %error, "expired UI session key cleanup failed");
                }
                0
            }
        }
    }

    async fn attempt(&self, lock_acquired: &mut bool) -> Result<i64, BodyError> {
        if !self.acquire_lock(lock_acquired).await? {
            return Ok(0);
        }
        tracing::info!("Starting expired UI session key cleanup...");
        let Some(tokens) = self.expired_tokens().await? else {
            return Ok(0);
        };
        let caller = internal_jobs_caller().map_err(BodyError::Identity)?;
        let deletion = self
            .deleter
            .delete(&tokens, &caller, Some(INTERNAL_JOBS_API_KEY))
            .await
            .map_err(BodyError::Delete)?;
        self.deleted_hook(&tokens, &deletion, &caller).await?;
        let count = deleted_token_count(&tokens, &deletion.response).map_err(BodyError::Count)?;
        tracing::info!(count, "Deleted expired UI session key(s)");
        Ok(count)
    }

    async fn acquire_lock(&self, lock_acquired: &mut bool) -> Result<bool, BodyError> {
        let Some(lock) = self.lock.filter(|lock| lock.has_cache()) else {
            return Ok(true);
        };
        let acquired = lock
            .acquire(CLEANUP_JOB_NAME)
            .await
            .map_err(BodyError::Lock)?;
        if acquired != Some(true) {
            tracing::debug!(
                "expired UI session key cleanup: another pod is already running cleanup or the Redis lock acquisition failed - skipping this cycle"
            );
            return Ok(false);
        }
        *lock_acquired = true;
        Ok(true)
    }

    async fn expired_tokens(&self) -> Result<Option<Vec<String>>, BodyError> {
        let before = self.clock.now();
        let rows = self
            .rows
            .find_expired(UI_TEAM_ID, before, self.batch_size)
            .await
            .map_err(BodyError::Rows)?;
        if rows.is_empty() {
            tracing::debug!("No expired UI session keys found");
            return Ok(None);
        }
        let tokens: Vec<String> = rows
            .iter()
            .filter_map(|row| {
                row.token
                    .as_ref()
                    .map(|token| token.expose_secret().to_owned())
            })
            .collect();
        if tokens.is_empty() {
            return Ok(None);
        }
        Ok(Some(tokens))
    }

    async fn deleted_hook(
        &self,
        tokens: &[String],
        deletion: &SessionDeletion,
        caller: &DeleteCaller,
    ) -> Result<(), BodyError> {
        let request = KeyRequest {
            keys: Some(tokens.to_vec()),
            key_aliases: None,
        };
        let response = hook_response(&deletion.response);
        self.hook
            .deleted(DeletedKeyHookCall {
                request: &request,
                rows: &deletion.rows,
                response: &response,
                caller,
                litellm_changed_by: Some(INTERNAL_JOBS_API_KEY),
            })
            .await
            .map_err(BodyError::Hook)
    }

    async fn release(&self, lock_acquired: bool) -> Result<(), CleanupError> {
        let Some(lock) = self.lock else {
            return Ok(());
        };
        if !lock_acquired || !lock.has_cache() {
            return Ok(());
        }
        lock.release(CLEANUP_JOB_NAME)
            .await
            .map_err(CleanupError::Release)
    }
}

// UserAPIKeyAuth.get_litellm_internal_jobs_user_api_key_auth, read as B777's caller fields
fn internal_jobs_caller() -> Result<DeleteCaller, IdentityError> {
    let principal = system_principal(&SystemPrincipal::Jobs).map_err(IdentityError::Principal)?;
    let value = serde_json::to_value(&principal).map_err(IdentityError::Caller)?;
    serde_json::from_value(value).map_err(IdentityError::Caller)
}

// response or {}: the hook never sees the null a racing delete can answer with
fn hook_response(response: &JsonData) -> JsonData {
    match response {
        JsonData::Null => JsonData::Object(BTreeMap::new()),
        JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_)
        | JsonData::Object(_) => response.clone(),
    }
}

#[derive(Debug, thiserror::Error)]
enum IdentityError {
    #[error("the internal jobs principal could not be built")]
    Principal(#[source] AuthError),
    #[error("the internal jobs caller fields could not be read")]
    Caller(#[source] serde_json::Error),
}

#[derive(Debug, thiserror::Error)]
enum BodyError {
    #[error("the cleanup job lock failed")]
    Lock(#[source] CleanupLockError),
    #[error("the expired session key query failed")]
    Rows(#[source] ExpiredRowsError),
    #[error("the internal jobs identity could not be built")]
    Identity(#[source] IdentityError),
    #[error("the expired session key deletion failed")]
    Delete(#[source] SessionDeletionError),
    #[error("the deleted key hook failed")]
    Hook(#[source] HookError),
    #[error("the deletion response could not be counted")]
    Count(#[source] CountError),
}

impl BodyError {
    const fn is_not_found(&self) -> bool {
        match self {
            Self::Delete(error) => error.is_not_found(),
            Self::Lock(_) | Self::Rows(_) | Self::Identity(_) | Self::Hook(_) | Self::Count(_) => {
                false
            }
        }
    }
}
