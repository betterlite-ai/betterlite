use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_core::budget_reset::compute_budget_reset_at;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::BudgetLimitEntry;
use betterlite_models::decisions::Json;
use betterlite_secrets::secret_codec::diagnostics::SecretDiagnostics;
use betterlite_secrets::secret_codec::{NonceSource, StoredCipher};

use betterlite_server_management::access_group_sync::cache::AccessGroupCache;
use betterlite_server_management::access_group_sync::key::KeyMembershipDatabase;
use betterlite_server_management::key_policy_fields::generate::generate_budget_windows;
use betterlite_server_management::key_policy_fields::model_budget::validate_model_max_budget;
use betterlite_server_management::key_policy_fields::{
    ClockError, KeyClock, microsecond_precision, shifted_by, zulu_datetime,
};
use betterlite_server_management::router_weight_references::settings::validate_settings_weights;

use super::Row;
use super::encoding::{encoded, money};
use super::error::KeyPersistenceError;
use super::input::GenerateKeyInput;
use super::json::decision_from;
use super::metadata::{MetadataLimits, metadata_json_with_limits};
use super::payload::{key_data, user_data};
use super::persist::write_rows;
use super::settings::{KeyPersistenceSettings, KeyPersistenceState};

pub async fn generate_key_helper_fn<N, D, Database, Cache>(
    state: &KeyPersistenceState<'_, Database, Cache>,
    input: &GenerateKeyInput,
    cipher: &StoredCipher<N, D>,
    random: &(dyn NonceSource + Sync),
) -> Result<Row, KeyPersistenceError>
where
    N: NonceSource + Sync,
    D: SecretDiagnostics + Sync,
    Database: KeyMembershipDatabase + ?Sized,
    Cache: AccessGroupCache + ?Sized,
{
    let Some(store) = state.database else {
        return Err(KeyPersistenceError::NoDatabase);
    };
    let router = router_decisions(input);
    validate_settings_weights(
        router.as_ref(),
        input.team_id.as_deref(),
        state.models,
        state.configured,
    )
    .await?;
    let prepared = prepare(input, cipher, state.clock, random, state.settings)?;
    write_rows(store, state, input, prepared).await
}

// the router settings reach the weight validator as the same JSON value the other router code carries
fn router_decisions(input: &GenerateKeyInput) -> Option<Json> {
    input.router_settings.as_ref().map(|values| {
        Json::Object(
            values
                .iter()
                .map(|(name, value)| (name.clone(), decision_from(value)))
                .collect(),
        )
    })
}

pub(super) struct Prepared {
    pub(super) token: String,
    pub(super) user_data: Row,
    pub(super) key_data: Row,
}

pub(super) struct Computed {
    pub(super) token: String,
    pub(super) expires: JsonData,
    pub(super) key_reset_at: JsonData,
    pub(super) reset_at: JsonData,
    pub(super) budget_limits: JsonData,
    pub(super) aliases: JsonData,
    pub(super) config: JsonData,
    pub(super) permissions: JsonData,
    pub(super) router: JsonData,
    pub(super) metadata: JsonData,
    pub(super) model_max_budget: JsonData,
    pub(super) budget_fallbacks: JsonData,
    pub(super) spend: JsonData,
    pub(super) max_budget: JsonData,
    pub(super) key_max_budget: JsonData,
}

pub(super) fn prepare<N, D>(
    input: &GenerateKeyInput,
    cipher: &StoredCipher<N, D>,
    clock: KeyClock<'_>,
    random: &(dyn NonceSource + Sync),
    settings: &KeyPersistenceSettings,
) -> Result<Prepared, KeyPersistenceError>
where
    N: NonceSource,
    D: SecretDiagnostics,
{
    let computed = computed(input, cipher, clock, random, settings)?;
    let user_data = user_data(input, &computed);
    let key_data = key_data(input, &computed);
    Ok(Prepared {
        token: computed.token,
        user_data,
        key_data,
    })
}

// Field order is the source's evaluation order, so a run with two bad inputs fails on the earlier one.
fn computed<N, D>(
    input: &GenerateKeyInput,
    cipher: &StoredCipher<N, D>,
    clock: KeyClock<'_>,
    random: &(dyn NonceSource + Sync),
    settings: &KeyPersistenceSettings,
) -> Result<Computed, KeyPersistenceError>
where
    N: NonceSource,
    D: SecretDiagnostics,
{
    let token = chosen_token(input, settings.generated_key_length, random)?;
    Ok(Computed {
        token,
        expires: expiry(input.duration.as_deref(), clock)?,
        key_reset_at: reset_at(input.key_budget_duration.as_deref(), clock)?,
        reset_at: reset_at(input.budget_duration.as_deref(), clock)?,
        budget_limits: budget_limits_json(input.budget_limits.as_deref(), clock)?,
        aliases: encoded(input.aliases.0.as_ref(), "null")?,
        config: encoded(input.config.0.as_ref(), "null")?,
        permissions: encoded(input.permissions.0.as_ref(), "null")?,
        router: encoded(input.router_settings.as_ref(), "{}")?,
        metadata: serde_json::from_str::<JsonData>(&metadata_json_with_limits(
            input.metadata.0.as_ref(),
            limits(input),
            cipher,
        )?)?,
        model_max_budget: validated_model_budget(input)?,
        budget_fallbacks: JsonData::Object(fallback_fields(input)),
        spend: money(Some(input.spend))?,
        max_budget: money(input.max_budget)?,
        key_max_budget: money(input.key_max_budget)?,
    })
}

pub(super) fn limits(input: &GenerateKeyInput) -> MetadataLimits<'_> {
    MetadataLimits {
        model_rpm_limit: input.model_rpm_limit.as_ref(),
        model_tpm_limit: input.model_tpm_limit.as_ref(),
        mcp_rpm_limit: input.mcp_rpm_limit.as_ref(),
        tag_rpm_limit: input.tag_rpm_limit.as_ref(),
        guardrails: input.guardrails.as_deref(),
        policies: input.policies.as_deref(),
        prompts: input.prompts.as_deref(),
    }
}

// the fallback map's values are model lists, so each becomes a JSON array before the blob is encoded
fn fallback_fields(input: &GenerateKeyInput) -> BTreeMap<String, JsonData> {
    let Some(values) = &input.budget_fallbacks else {
        return BTreeMap::new();
    };
    values
        .iter()
        .map(|(name, models)| {
            let list = models.iter().cloned().map(JsonData::String).collect();
            (name.clone(), JsonData::Array(list))
        })
        .collect()
}

fn validated_model_budget(input: &GenerateKeyInput) -> Result<JsonData, KeyPersistenceError> {
    validate_model_max_budget(input.model_max_budget.0.as_ref())?;
    encoded(input.model_max_budget.0.as_ref(), "null").map_err(KeyPersistenceError::from)
}

pub(super) fn chosen_token(
    input: &GenerateKeyInput,
    length: usize,
    random: &(dyn NonceSource + Sync),
) -> Result<String, KeyPersistenceError> {
    if let Some(token) = &input.token {
        return Ok(token.clone());
    }
    if let Some(key) = &input.key {
        return Ok(key.clone());
    }
    let mut bytes = vec![0_u8; length];
    random.fill(&mut bytes)?;
    Ok(format!("sk-{}", URL_SAFE_NO_PAD.encode(bytes)))
}

pub(super) fn expiry(duration: Option<&str>, clock: KeyClock<'_>) -> Result<JsonData, ClockError> {
    let Some(spec) = duration else {
        return Ok(JsonData::Null);
    };
    let instant = shifted_by(clock.now, spec, clock)?;
    Ok(JsonData::String(zulu_datetime(instant)))
}

pub(super) fn reset_at(
    duration: Option<&str>,
    clock: KeyClock<'_>,
) -> Result<JsonData, ClockError> {
    let Some(spec) = duration else {
        return Ok(JsonData::Null);
    };
    let at = compute_budget_reset_at(spec, clock.reset, clock.now, clock.database).map_err(
        |source| ClockError::Duration {
            spec: spec.to_owned(),
            source,
        },
    )?;
    Ok(JsonData::String(zulu_datetime(microsecond_precision(
        at.instant,
    ))))
}

pub(super) fn budget_limits_json(
    windows: Option<&[BudgetLimitEntry]>,
    clock: KeyClock<'_>,
) -> Result<JsonData, KeyPersistenceError> {
    let Some(list) = generate_budget_windows(windows, clock)? else {
        return Ok(JsonData::Null);
    };
    Ok(JsonData::Array(list))
}
