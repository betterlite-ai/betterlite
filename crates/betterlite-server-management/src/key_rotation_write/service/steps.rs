use std::collections::BTreeMap;

use betterlite_auth::auth_context_sources::sso::abbreviate_api_key;
use betterlite_auth::auth_end_users::defaults::key_end_user_budget_id;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::key_user_writes::json_text::{SerdeJsonEncoder, jsonify_object};
use secrecy::{ExposeSecret as _, SecretString};

use crate::access_group_sync::key::KeyAccessGroupUpdate;
use crate::key_delegation::ownership::validate_ownership_change;
use crate::key_delegation::request::KeyDelegationRequest;
use crate::key_events::types::RotatedEvent;
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::key_limit_policy::upperbound::{TimeContext, enforce_upperbound};
use crate::key_patch_fields::accessors::requested_end_user_budget_id;
use crate::key_patch_fields::{Row, string_of};
use crate::key_policy_fields::regenerate::regenerate_as_update_request;
use crate::key_policy_fields::{microsecond_precision, zulu_datetime};
use betterlite_server_base::key_fields::decode::TypedValue;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::key_fields::policy::PolicyRequestBody;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use betterlite_server_base::key_fields::shared::with_settings_updated_at;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;

use super::super::error::RotationError;
use super::super::grace::{GraceDecision, GraceTime, grace_decision};
use super::super::token::{KeyLengths, get_new_token};
use super::Rotation;

pub(super) struct MintedToken {
    pub secret: SecretString,
    pub hash: String,
    pub abbreviation: String,
}

// get_new_token, then the unconditional hash and the B881 abbreviation every rotation response carries
pub(super) fn mint_token(rotation: &Rotation<'_>) -> Result<MintedToken, RotationError> {
    let settings = rotation.settings;
    let lengths = KeyLengths {
        minimum_custom_key_length: settings.config.minimum_custom_key_length,
        generated_key_length: settings.config.generated_key_length,
    };
    let secret = get_new_token(
        rotation.input.data,
        settings.policy,
        &lengths,
        settings.randomness,
    )?;
    Ok(MintedToken {
        hash: hash_token(secret.expose_secret()),
        abbreviation: abbreviate_api_key(&secret, lengths.minimum_custom_key_length),
        secret,
    })
}

// ownership first, then org membership only for a changed nonnull org, then the three body guards
pub(super) async fn guard(rotation: &Rotation<'_>) -> Result<(), RotationError> {
    let input = rotation.input;
    let delegation = input
        .data
        .map(|data| KeyDelegationRequest::from(&data.base));
    validate_ownership_change(
        delegation.as_ref(),
        input.existing.user_id.as_deref(),
        input.caller,
    )?;
    let Some(data) = input.data else {
        return Ok(());
    };
    let organization = data
        .generate
        .organization_id
        .as_ref()
        .and_then(Option::as_ref);
    if let Some(selected) = organization {
        let changed = Some(selected.as_str()) != input.existing.org_id.as_deref();
        if changed && input.caller.role != Some(UserRole::ProxyAdmin) {
            rotation.effects.organization(selected).await?;
        }
    }
    let metadata = &input.existing.metadata.0;
    rotation
        .effects
        .output_token_estimates(data, metadata)
        .await?;
    rotation.effects.batch_limits(data, metadata).await?;
    let requested = requested_end_user_budget_id(&data.base);
    let existing = key_end_user_budget_id(Some(&input.existing.metadata));
    rotation
        .effects
        .end_user_budget(requested.as_deref(), existing)
        .await
}

// a body becomes the update request B1224's hook and B894's prepare read; an empty patch runs neither
pub(super) async fn patch_for(rotation: &Rotation<'_>) -> Result<Row, RotationError> {
    let Some(data) = rotation.input.data else {
        return Ok(Row::new());
    };
    let Some(request) = regenerate_as_update_request(rotation.input.hashed_key, data)? else {
        return Ok(Row::new());
    };
    rotation.effects.update_hook(&request).await?;
    enforce_limits(rotation, &request)?;
    let patch = rotation
        .effects
        .prepare(&request, rotation.input.existing, rotation.time)
        .await?;
    let alias = patch.get("key_alias").and_then(string_of);
    if alias != rotation.input.existing.key_alias.as_deref() {
        rotation.effects.validate_alias(alias)?;
    }
    Ok(patch)
}
fn enforce_limits(
    rotation: &Rotation<'_>,
    request: &UpdateKeyRequest,
) -> Result<(), RotationError> {
    let limits = KeyLimitRequest::from(request);
    let context = TimeContext {
        now: rotation.time.now,
        timezone: rotation.time.timezone,
        database: rotation.time.database,
    };
    enforce_upperbound(&limits, rotation.settings.upperbounds, false, &context)?;
    Ok(())
}

// the policy request is the route's body, or an empty RegenerateKeyRequest when there was none
pub(super) fn policy_body(
    data: Option<&RegenerateKeyRequest>,
) -> Result<PolicyRequestBody, DecodeError> {
    let Some(body) = data else {
        let empty = RegenerateKeyRequest::read(&TypedValue {
            json: JsonData::Object(BTreeMap::new()),
        })?;
        return Ok(PolicyRequestBody::Regenerate(empty));
    };
    Ok(PolicyRequestBody::Regenerate(body.clone()))
}

// B1224's hook and prepare, then the unified policy hook and the object-permission upsert
pub(super) async fn apply_policy(
    rotation: &Rotation<'_>,
) -> Result<(Row, Option<String>), RotationError> {
    let mut patch = patch_for(rotation).await?;
    let body = policy_body(rotation.input.data)?;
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
    Ok((patch, permission))
}

// token/abbreviation over the prepared patch, stringified through B2362 and stamped like B770
pub(super) fn stamp_update_data(
    rotation: &Rotation<'_>,
    patch: Row,
    token: &MintedToken,
) -> BTreeMap<String, JsonData> {
    let mut update = BTreeMap::from([
        (String::from("token"), JsonData::String(token.hash.clone())),
        (
            String::from("key_name"),
            JsonData::String(token.abbreviation.clone()),
        ),
    ]);
    update.extend(patch);
    update.entry(String::from("updated_at")).or_insert_with(|| {
        JsonData::String(zulu_datetime(microsecond_precision(rotation.time.now)))
    });
    let jsonified = jsonify_object(&update, &SerdeJsonEncoder);
    with_settings_updated_at(&jsonified, rotation.time.now)
}

// updated_token_dict: key is the raw secret, token_id the hash the row was stored under
pub(super) fn response_data(
    row: Option<Row>,
    token: &SecretString,
) -> Result<BTreeMap<String, JsonData>, RotationError> {
    let mut fields = row.unwrap_or_default();
    fields.insert(
        String::from("key"),
        JsonData::String(token.expose_secret().to_owned()),
    );
    let token_id = fields
        .remove("token")
        .ok_or(RotationError::MissingTokenId)?;
    fields.insert(String::from("token_id"), token_id);
    Ok(fields)
}

// GenerateKeyResponse.model_validate runs after every credential swap, as in the source
pub(super) fn response(
    fields: BTreeMap<String, JsonData>,
) -> Result<GenerateKeyResponse, RotationError> {
    Ok(GenerateKeyResponse::read(&TypedValue {
        json: JsonData::Object(fields),
    })?)
}

// _insert_deprecated_key: empty skips, a bad format warns, another parse error propagates, an upsert error warns
pub(super) async fn deprecated(
    rotation: &Rotation<'_>,
    new_hash: &str,
) -> Result<(), RotationError> {
    let request_grace = rotation
        .input
        .data
        .and_then(|data| data.regenerate.grace_period.as_ref()?.as_deref());
    let spec = rotation.settings.config.grace_period_for(request_grace);
    if spec.is_empty() {
        return Ok(());
    }
    let time = GraceTime {
        now: rotation.time.now,
        timezone: rotation.time.timezone,
        database: rotation.time.database,
    };
    let revoke_at = match grace_decision(spec, &time)? {
        GraceDecision::Skip => return Ok(()),
        GraceDecision::InvalidFormat { spec: invalid } => {
            tracing::warn!(
                "Invalid grace_period format: {invalid}. Expected format like '24h', '2d'."
            );
            return Ok(());
        }
        GraceDecision::Retain(revoke_at) => revoke_at,
    };
    match rotation
        .effects
        .deprecated(rotation.input.hashed_key, new_hash, revoke_at)
        .await
    {
        Ok(()) => {
            tracing::debug!("Deprecated key retained for {spec} (revoke_at: {revoke_at})");
        }
        Err(error) => {
            tracing::warn!("Failed to insert deprecated key for grace period: {error}");
        }
    }
    Ok(())
}

// credential invalidation already ran; the group hash swap runs after it and its failure is not undone
pub(super) async fn sync_groups(
    rotation: &Rotation<'_>,
    new_hash: &str,
) -> Result<(), RotationError> {
    let update = rotation
        .input
        .data
        .map(|data| match &data.base.key_fields.access_group_ids {
            None => KeyAccessGroupUpdate::Absent,
            Some(None) => KeyAccessGroupUpdate::Cleared,
            Some(Some(access_group_ids)) => KeyAccessGroupUpdate::Groups(access_group_ids),
        });
    let existing = rotation.input.existing.access_group_ids.as_deref();
    rotation
        .effects
        .sync_groups(rotation.input.hashed_key, new_hash, update, existing)
        .await
}

// KeyManagementEventHooks.async_key_rotated_hook queued last, after the response validated
pub(super) fn queue_rotated(rotation: &Rotation<'_>, response: GenerateKeyResponse) {
    let event = RotatedEvent {
        data: rotation.input.data.cloned(),
        row: rotation.input.existing.clone(),
        response,
    };
    rotation.effects.queue_rotated(
        event,
        rotation.input.event_caller.clone(),
        rotation.input.changed_by,
    );
}
