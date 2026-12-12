pub mod changed_by;
pub mod error;
pub mod fixtures;
pub mod ports;
pub mod record;
mod tests;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::hash_token_if_needed;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::management_guards::amounts::Amount;
use secrecy::{ExposeSecret as _, SecretString};

use self::ports::{Prepared, UpdateEffects, WriteMode};
use crate::key_management::error::CaughtFailure;
use crate::key_patch_fields::accessors::resolve_token_to_update;
use crate::key_patch_fields::soft_budget::{MAX_BUDGET, SOFT_BUDGET, validate_budget};
use crate::key_patch_fields::{Row, string_of};

pub async fn run<E>(effects: &E, data: UpdateKeyRequest) -> Result<Row, Box<ProxyException>>
where
    E: UpdateEffects,
{
    apply(
        effects,
        prepare(effects, data).await.map_err(error::caught)?,
    )
    .await
    .map_err(error::caught)
}

fn validate_budgets(data: &UpdateKeyRequest) -> Result<(), CaughtFailure> {
    validate_budget(
        MAX_BUDGET,
        data.base
            .base
            .max_budget
            .flatten()
            .map(|value| Amount::Finite(value.0)),
    )?;
    validate_budget(
        SOFT_BUDGET,
        data.update
            .soft_budget
            .flatten()
            .map(|value| Amount::Finite(value.0)),
    )?;
    Ok(())
}

async fn prepare<E>(effects: &E, mut data: UpdateKeyRequest) -> Result<Prepared, CaughtFailure>
where
    E: UpdateEffects,
{
    validate_budgets(&data)?;
    let existing = effects.resolve(&data).await?;
    let requested = data
        .base
        .key_fields
        .key
        .as_ref()
        .and_then(Option::as_ref)
        .map(secrecy::ExposeSecret::expose_secret);
    let stored = existing
        .token
        .as_ref()
        .map(secrecy::ExposeSecret::expose_secret);
    let key = SecretString::from(resolve_token_to_update(requested, stored)?);
    data.base.key_fields.key = Some(Some(key.clone()));
    effects.authorize(&mut data, &existing).await?;
    effects.update_hook(&data).await?;
    effects.upperbound(&data)?;
    let mut values = effects.prepare(&data, &existing).await?;
    let alias = values.get("key_alias").and_then(string_of);
    if alias != existing.key_alias.as_deref() {
        effects.alias(alias)?;
    }
    effects.unique(alias, &existing).await?;
    effects.rotate(&mut values, &existing)?;
    effects.policy(&data, &existing, &values).await?;
    Ok(Prepared {
        data,
        existing,
        key,
        values,
    })
}

async fn apply<E>(effects: &E, mut prepared: Prepared) -> Result<Row, CaughtFailure>
where
    E: UpdateEffects,
{
    effects.database()?;
    effects
        .permission(&mut prepared.values, &prepared.existing)
        .await?;
    let new_permission = prepared
        .values
        .get("object_permission_id")
        .and_then(string_of)
        .map(str::to_owned);
    let mode = if prepared.data.update.soft_budget.is_some() {
        WriteMode::SoftBudget
    } else {
        WriteMode::Ordinary
    };
    let response = effects
        .write(&prepared.data, &prepared.existing, prepared.values, mode)
        .await?;
    let hash = hash_token_if_needed(prepared.key.expose_secret());
    invalidate(
        effects,
        &prepared.data,
        &prepared.existing,
        new_permission.as_deref(),
        &hash,
    )
    .await?;
    finish(
        effects,
        prepared.data,
        prepared.existing,
        prepared.key,
        response,
    )
    .await
}

async fn invalidate<E>(
    effects: &E,
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    new_permission: Option<&str>,
    hash: &str,
) -> Result<(), CaughtFailure>
where
    E: UpdateEffects,
{
    effects
        .permissions_changed(existing.object_permission_id.as_deref(), new_permission)
        .await?;
    effects.evict(hash).await?;
    effects.groups(data, existing, hash).await
}

async fn finish<E>(
    effects: &E,
    data: UpdateKeyRequest,
    existing: LiteLLMVerificationToken,
    key: SecretString,
    response: Option<Row>,
) -> Result<Row, CaughtFailure>
where
    E: UpdateEffects,
{
    let hash = hash_token_if_needed(key.expose_secret());
    if let Some(spend) = data.update.spend.flatten() {
        let counter = format!("spend:key:{hash}");
        effects.memory(&counter, spend.0, 60)?;
        if effects.has_redis()
            && let Err(failure) = effects.redis(&counter, spend.0, 60).await
        {
            tracing::warn!(error = %failure.message(), "Spend counter update failed in Redis; budget checks may see stale spend until expiration");
        }
    }
    effects.enqueue(data, existing, &response);
    let stored = response.ok_or_else(|| CaughtFailure::Failure {
        class: "ValueError",
        message: "Key update returned no response".to_owned(),
    })?;
    let mut result = Row::from([(
        "key".to_owned(),
        JsonData::String(key.expose_secret().to_owned()),
    )]);
    result.extend(stored);
    Ok(result)
}
