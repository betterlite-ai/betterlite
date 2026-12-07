mod steps;

use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::key_limit_policy::UpperboundKeyGenerateParams;
use betterlite_config::sections::key_rotation_write::Settings as KeyRotationSettings;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::hash_token_if_needed;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

use crate::key_delegation::caller::Caller;
use crate::key_events::types::KeyEventCaller;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;

use super::effects::RotationEffects;
use super::error::RotationError;
use super::token::{CustomKeyPolicy, RandomSource};

pub struct RotationTime<'run> {
    pub now: DateTime<Utc>,
    pub reset: &'run BudgetResetSettings,
    pub timezone: Option<&'run str>,
    pub database: &'run TimeZoneDatabase,
}

pub struct RotationSettings<'run> {
    pub config: &'run KeyRotationSettings,
    pub upperbounds: Option<&'run UpperboundKeyGenerateParams>,
    pub policy: &'run dyn CustomKeyPolicy,
    pub randomness: &'run dyn RandomSource,
}

pub struct Regeneration<'run> {
    pub existing: &'run LiteLLMVerificationToken,
    pub key: &'run str,
    pub hashed_key: &'run str,
    pub data: Option<&'run RegenerateKeyRequest>,
    pub caller: Caller,
    pub event_caller: &'run KeyEventCaller,
    pub identity: &'run CallerIdentity,
    pub changed_by: Option<&'run str>,
}

pub struct Rotation<'run> {
    pub effects: &'run dyn RotationEffects,
    pub settings: &'run RotationSettings<'run>,
    pub time: &'run RotationTime<'run>,
    pub input: &'run Regeneration<'run>,
}

// _execute_virtual_key_regeneration in the source's order: guards, token, policy, writes, caches, groups, event
pub async fn execute_regeneration(
    rotation: &Rotation<'_>,
) -> Result<GenerateKeyResponse, RotationError> {
    steps::guard(rotation).await?;
    let token = steps::mint_token(rotation)?;
    let (patch, permission) = steps::apply_policy(rotation).await?;
    let update_data = steps::stamp_update_data(rotation, patch, &token);
    let jwt_keys = rotation
        .effects
        .jwt_mapping_keys(rotation.input.hashed_key)
        .await?;
    rotation
        .effects
        .archive(
            rotation.input.existing,
            rotation.input.identity,
            rotation.input.changed_by,
        )
        .await?;
    steps::deprecated(rotation, &token.hash).await?;
    let row = rotation
        .effects
        .update_token(rotation.input.hashed_key, &update_data)
        .await?;
    let fields = steps::response_data(row, &token.secret)?;
    rotation
        .effects
        .invalidate_permissions([
            rotation.input.existing.object_permission_id.clone(),
            permission,
        ])
        .await;
    if !rotation.input.hashed_key.is_empty() || !rotation.input.key.is_empty() {
        let hashed_key = hash_token_if_needed(rotation.input.key);
        rotation.effects.delete_key_cache(&hashed_key).await;
    }
    rotation.effects.evict_mappings(&jwt_keys).await;
    steps::sync_groups(rotation, &token.hash).await?;
    let response = steps::response(fields)?;
    steps::queue_rotated(rotation, response.clone());
    Ok(response)
}
