use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_auth::resolved_key::factories::{SystemPrincipal, system_principal};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::key_rotation::{MINIMUM_LOCK_TTL_SECONDS, Settings};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::key_fields::decode::TypedValue;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use jiff::tz::TimeZoneDatabase;
use secrecy::ExposeSecret as _;

use super::INTERNAL_JOBS_SERVICE_ACCOUNT;
use super::ROTATION_JOB_NAME;
use super::ports::{
    DueKeys, ExpiredDeprecatedRows, KeyRegenerator, RotatedHook, RotationClock, RotationLock,
    RotationScheduleWrites, RotationStoreError,
};
use crate::key_create_caller::CreateCaller;
use crate::key_events::types::RotatedEvent;
use crate::key_policy_fields::{KeyClock, shifted_by};
use crate::key_regenerate::ports::Regenerated;

// KeyRotationManager: the prisma client, the pod-lock manager and the clock become ports
pub struct KeyRotationManager<'run> {
    pub due_keys: &'run dyn DueKeys,
    pub deprecated: &'run dyn ExpiredDeprecatedRows,
    pub schedule: &'run dyn RotationScheduleWrites,
    pub lock: Option<&'run dyn RotationLock>,
    pub regenerator: &'run dyn KeyRegenerator,
    pub hook: &'run dyn RotatedHook,
    pub clock: &'run dyn RotationClock,
    pub settings: &'run Settings,
    pub reset: &'run BudgetResetSettings,
    pub database: &'run TimeZoneDatabase,
}

impl KeyRotationManager<'_> {
    // process_rotations: one lease, the expired deprecated rows, the due keys, then each rotation, with the release in the finally
    pub async fn process_rotations(&self) {
        let mut lock_acquired = false;
        if let Err(error) = self.run_cycle(&mut lock_acquired).await {
            tracing::error!("Key rotation process failed: {error}");
        }
        if lock_acquired {
            if let Some(lock) = self.lock.filter(|lock| lock.has_cache()) {
                lock.release(ROTATION_JOB_NAME).await;
            }
        }
    }

    async fn run_cycle(&self, lock_acquired: &mut bool) -> Result<(), CycleError> {
        if !self.acquire(lock_acquired).await {
            return Ok(());
        }
        tracing::info!("Starting scheduled key rotation check...");
        self.cleanup_deprecated().await;
        let keys = self
            .due_keys
            .find_due(self.clock.now())
            .await
            .map_err(CycleError::Find)?;
        if keys.is_empty() {
            tracing::debug!("No keys are due for rotation at this time");
            return Ok(());
        }
        tracing::info!(count = keys.len(), "Found keys due for rotation");
        for key in &keys {
            self.rotate_and_log(key).await;
        }
        Ok(())
    }

    // another pod holds the lease, or Redis answered no: the cycle ends before any read and the finally releases nothing
    async fn acquire(&self, lock_acquired: &mut bool) -> bool {
        let Some(lock) = self.lock.filter(|lock| lock.has_cache()) else {
            return true;
        };
        let ttl = self.settings.lock_ttl_seconds.max(MINIMUM_LOCK_TTL_SECONDS);
        if lock.acquire(ROTATION_JOB_NAME, ttl).await == Some(true) {
            *lock_acquired = true;
            return true;
        }
        tracing::warn!(
            "Key rotation: another pod is already running rotation or Redis lock acquisition failed; skipping this cycle. Keys will be rotated on the next cycle."
        );
        false
    }

    // a missing deprecated table and any other cleanup error is a debug line, never a cycle failure
    async fn cleanup_deprecated(&self) {
        match self.deprecated.delete_before(self.clock.now()).await {
            Ok(0) => {}
            Ok(count) => tracing::debug!(count, "Cleaned up expired deprecated key(s)"),
            Err(error) => tracing::debug!(
                error = %error,
                "Deprecated key cleanup skipped (table may not exist)"
            ),
        }
    }

    async fn rotate_and_log(&self, key: &LiteLLMVerificationToken) {
        match self.rotate_key(key).await {
            Ok(()) => {
                let identifier = key_identifier(key);
                tracing::info!(key = %identifier, "Successfully rotated key");
            }
            Err(error) => {
                let identifier = key_identifier(key);
                tracing::error!(key = %identifier, error = %error, "Failed to rotate key");
            }
        }
    }

    // _rotate_key: one regenerate call, the new token's schedule, then the hook, which only a typed response reaches
    async fn rotate_key(&self, key: &LiteLLMVerificationToken) -> Result<(), RotationKeyError> {
        let request = self.regenerate_request(key)?;
        let caller = internal_jobs_caller().map_err(RotationKeyError::Identity)?;
        let response = self
            .regenerator
            .regenerate(&request, key, &caller, INTERNAL_JOBS_SERVICE_ACCOUNT)
            .await
            .map_err(|error| RotationKeyError::Regenerate {
                message: error.message(),
            })?;
        let Regenerated::Typed(response) = response else {
            return Ok(());
        };
        self.record_schedule(key, &response).await?;
        let event = RotatedEvent {
            data: Some(request),
            row: key.clone(),
            response,
        };
        self.hook
            .rotated(event, &caller, INTERNAL_JOBS_SERVICE_ACCOUNT)
            .await
            .map_err(|error| RotationKeyError::Hook {
                message: error.message(),
            })
    }

    fn regenerate_request(
        &self,
        key: &LiteLLMVerificationToken,
    ) -> Result<RegenerateKeyRequest, RotationKeyError> {
        let token = key
            .token
            .as_ref()
            .map(|token| token.expose_secret().to_owned())
            .unwrap_or_default();
        let mut fields = BTreeMap::from([(String::from("key"), JsonData::String(token))]);
        if let Some(alias) = key.key_alias.as_deref() {
            fields.insert(
                String::from("key_alias"),
                JsonData::String(alias.to_owned()),
            );
        }
        if let Some(grace) = self.settings.grace_period.as_deref() {
            fields.insert(
                String::from("grace_period"),
                JsonData::String(grace.to_owned()),
            );
        }
        RegenerateKeyRequest::read(&TypedValue {
            json: JsonData::Object(fields),
        })
        .map_err(RotationKeyError::Request)
    }

    // the second write only lands on a typed response whose token_id and nonempty interval are both there
    async fn record_schedule(
        &self,
        key: &LiteLLMVerificationToken,
        response: &GenerateKeyResponse,
    ) -> Result<(), RotationKeyError> {
        let Some(token_id) = response
            .response
            .token_id
            .as_ref()
            .and_then(Option::as_deref)
        else {
            return Ok(());
        };
        let Some(interval) = key
            .rotation_interval
            .as_deref()
            .filter(|interval| !interval.is_empty())
        else {
            return Ok(());
        };
        let now = self.clock.now();
        let next = shifted_by(
            now,
            interval,
            KeyClock {
                now,
                reset: self.reset,
                database: self.database,
            },
        )
        .map_err(|error| RotationKeyError::Clock {
            message: error.to_string(),
        })?;
        let count = key.rotation_count.0.unwrap_or(0).saturating_add(1);
        self.schedule
            .record(token_id, count, now, next)
            .await
            .map_err(RotationKeyError::Schedule)
    }
}

// UserAPIKeyAuth.get_litellm_internal_jobs_user_api_key_auth, read as B800's caller fields
fn internal_jobs_caller() -> Result<CreateCaller, IdentityError> {
    let principal = system_principal(&SystemPrincipal::Jobs).map_err(IdentityError::Principal)?;
    CreateCaller::from_auth(&principal).map_err(IdentityError::Caller)
}

// LiteLLM logs the first eight token characters when a key has no name; betterlite names the alias instead.
fn key_identifier(key: &LiteLLMVerificationToken) -> String {
    if let Some(name) = key.key_name.as_deref().filter(|name| !name.is_empty()) {
        return name.to_owned();
    }
    if let Some(alias) = key.key_alias.as_deref().filter(|alias| !alias.is_empty()) {
        return format!("alias {alias}");
    }
    String::from("unnamed key")
}

#[derive(Debug, thiserror::Error)]
pub enum CycleError {
    #[error("the due keys query failed")]
    Find(#[source] RotationStoreError),
}

#[derive(Debug, thiserror::Error)]
pub enum RotationKeyError {
    #[error("the regenerate request could not be built")]
    Request(#[source] DecodeError),
    #[error("the internal jobs identity could not be built")]
    Identity(#[source] IdentityError),
    #[error("the key could not be regenerated: {message}")]
    Regenerate { message: String },
    #[error("the next rotation time could not be computed: {message}")]
    Clock { message: String },
    #[error("the rotation schedule could not be recorded")]
    Schedule(#[source] RotationStoreError),
    #[error("the rotation hook failed: {message}")]
    Hook { message: String },
}

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("the internal jobs principal could not be built")]
    Principal(#[source] AuthError),
    #[error("the internal jobs caller fields could not be read")]
    Caller(#[source] serde_json::Error),
}
