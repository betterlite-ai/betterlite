use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_management::access_group_sync::key::postgres::PostgresKeyMembership;
use betterlite_server_management::access_group_sync::key::{
    KeyAccessGroupUpdate, sync_key_update_access_groups,
};
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::object_permissions::cache::invalidate_cached_object_permissions as invalidate_permissions; // ast-grep-ignore: no-long-names - LiteLLM names this cache invalidation
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;

use super::ProductionEffects;
use crate::routes::key_update::support::{NO_GROUPS_CACHE, failure};

#[cfg_attr(test, mutants::skip)]
pub(super) async fn permissions_changed(
    effects: &ProductionEffects<'_>,
    old: Option<&str>,
    new: Option<&str>,
) -> Result<(), CaughtFailure> {
    let Some(composed) = effects.composed else {
        return Ok(());
    };
    invalidate_permissions::<RedisAuthPubSub>(
        &[old, new],
        composed.invalidation.as_ref(),
        &PublishTasks::default(),
        None,
    )
    .await;
    Ok(())
}

#[cfg_attr(test, mutants::skip)]
pub(super) async fn evict(
    effects: &ProductionEffects<'_>,
    hash: &str,
) -> Result<(), CaughtFailure> {
    if let Some(composed) = effects.composed {
        composed.invalidation.delete_cache_key_object(hash).await;
    }
    Ok(())
}

#[cfg_attr(test, mutants::skip)]
pub(super) async fn groups(
    effects: &ProductionEffects<'_>,
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    hash: &str,
) -> Result<(), CaughtFailure> {
    let database = PostgresKeyMembership {
        client: effects.prisma,
    };
    let update = match data.base.key_fields.access_group_ids.as_ref() {
        None => KeyAccessGroupUpdate::Absent,
        Some(None) => KeyAccessGroupUpdate::Cleared,
        Some(Some(ids)) => KeyAccessGroupUpdate::Groups(ids.as_slice()),
    };
    let result = match effects.composed {
        Some(composed) => {
            sync_key_update_access_groups(
                &database,
                composed.invalidation.as_ref(),
                hash,
                update,
                existing.access_group_ids.as_deref(),
            )
            .await
        }
        None => {
            sync_key_update_access_groups(
                &database,
                &NO_GROUPS_CACHE,
                hash,
                update,
                existing.access_group_ids.as_deref(),
            )
            .await
        }
    };
    result.map_err(|error| failure(error.to_string()))
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn memory(
    effects: &ProductionEffects<'_>,
    counter: &str,
    value: Decimal,
    ttl: u64,
) -> Result<(), CaughtFailure> {
    let Some(composed) = effects.composed else {
        return Ok(());
    };
    let amount = value
        .to_f64()
        .ok_or_else(|| failure(String::from("the spend is not a float")))?;
    let seconds = f64::from(u32::try_from(ttl).unwrap_or(u32::MAX));
    composed
        .invalidation
        .spend
        .set_memory(counter, amount, seconds)
        .map_err(|error| failure(error.to_string()))
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn has_redis(effects: &ProductionEffects<'_>) -> bool {
    effects
        .composed
        .is_some_and(|composed| composed.invalidation.spend.redis_handle().is_some())
}

#[cfg_attr(test, mutants::skip)]
pub(super) async fn redis(
    effects: &ProductionEffects<'_>,
    counter: &str,
    value: Decimal,
    ttl: u64,
) -> Result<(), CaughtFailure> {
    let Some(composed) = effects.composed else {
        return Ok(());
    };
    let amount = value
        .to_f64()
        .ok_or_else(|| failure(String::from("the spend is not a float")))?;
    let seconds = f64::from(u32::try_from(ttl).unwrap_or(u32::MAX));
    composed
        .invalidation
        .spend
        .set_redis(counter, amount, seconds)
        .await
        .map_err(|error| failure(error.to_string()))
}
