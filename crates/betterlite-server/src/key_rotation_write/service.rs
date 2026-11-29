mod steps;

use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::key_limit_policy::UpperboundKeyGenerateParams;
use betterlite_config::sections::key_rotation_write::Settings as KeyRotationSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::hash_token_if_needed;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

use crate::audit_events::identity::CallerIdentity;
use crate::key_delegation::caller::Caller;
use crate::key_events::types::KeyEventCaller;
use crate::key_fields::regenerate::RegenerateKeyRequest;
use crate::key_fields::response::GenerateKeyResponse;

use super::effects::RotationEffects;
use super::error::RotationError;
use super::token::{CustomKeyPolicy, KeyLengths, RandomSource};

// the rotation's clock, reset policy and calendar data, as B199 and B894 read them
pub struct RotationTime<'a> {
    pub now: DateTime<Utc>,
    pub reset: &'a BudgetResetSettings,
    pub timezone: Option<&'a str>,
    pub database: &'a TimeZoneDatabase,
}

// the typed settings and injected randomness get_new_token and grace-period selection read
pub struct RotationSettings<'a> {
    pub config: &'a KeyRotationSettings,
    pub upperbounds: Option<&'a UpperboundKeyGenerateParams>,
    pub policy: &'a dyn CustomKeyPolicy,
    pub randomness: &'a dyn RandomSource,
}

// everything the route observed before the first step runs
pub struct Regeneration<'a> {
    pub existing: &'a LiteLLMVerificationToken,
    pub key: &'a str,
    pub hashed_key: &'a str,
    pub data: Option<&'a RegenerateKeyRequest>,
    pub caller: Caller,
    pub event_caller: &'a KeyEventCaller,
    pub identity: &'a CallerIdentity,
    pub changed_by: Option<&'a str>,
}

pub struct Rotation<'a> {
    pub effects: &'a dyn RotationEffects,
    pub settings: &'a RotationSettings<'a>,
    pub time: &'a RotationTime<'a>,
    pub input: &'a Regeneration<'a>,
}

impl RotationSettings<'_> {
    #[must_use]
    pub fn lengths(&self) -> KeyLengths {
        KeyLengths {
            minimum_custom_key_length: self.config.minimum_custom_key_length,
            generated_key_length: self.config.generated_key_length,
        }
    }
}

// _execute_virtual_key_regeneration in the source's order: guards, token, policy, writes, caches, groups, event
pub async fn execute_regeneration(
    rotation: &Rotation<'_>,
) -> Result<GenerateKeyResponse, RotationError> {
    steps::guard(rotation).await?;
    let token = steps::mint_token(rotation)?;
    let mut patch = steps::patch_for(rotation).await?;
    let body = steps::policy_body(rotation.input.data)?;
    rotation
        .effects
        .unified_policy(rotation.input.existing, &patch, body)
        .await?;
    let permission = rotation
        .effects
        .object_permission(
            &mut patch,
            rotation.input.existing.object_permission_id.as_deref(),
        )
        .await?;
    if let Some(permission_id) = permission.as_deref() {
        patch.insert(
            String::from("object_permission_id"),
            JsonData::String(permission_id.to_owned()),
        );
    }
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
