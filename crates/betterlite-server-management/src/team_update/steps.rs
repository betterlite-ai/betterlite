use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_base::management_guards::amounts;
use betterlite_server_base::management_guards::duration::validate_budget_duration;
use betterlite_server_base::management_guards::metadata::{
    METADATA_FIELDS, PREMIUM_METADATA_FIELDS, update_metadata_fields,
};
use betterlite_server_base::management_guards::team_budget::{
    ModelBudgetConfig, validate_team_model_max_budget,
};
use jiff::tz::TimeZoneDatabase;

use crate::key_patch_fields::soft_budget::validate_budget;
// ast-grep-ignore: no-long-names
use crate::team_member_budgets::backfill::backfill_team_member_budget_entries;
use crate::team_member_budgets::input::{
    MemberBudgetLimits, RosterMember, TEAM_MEMBER_BUDGET_ID, TEAM_MEMBER_FIELDS,
};
use crate::team_member_budgets::postgres::PostgresMemberBudgetTables;
// ast-grep-ignore: no-long-names
use crate::team_member_budgets::pure::strip_system_managed_metadata_keys;
use crate::team_request_contracts::shared::RequestProjection as _;
use crate::team_request_contracts::update::{UpdateTeamFields, UpdateTeamRequest};

use super::effects::TeamUpdateEffects;
use super::error::TeamUpdateError;

pub mod columns;
pub mod write;

pub const DB_NOT_CONNECTED_ERROR: &str = "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys";

// The three explicit budget fields, in the order the source checks them; null and absent both pass.
pub fn validate_budget_fields(fields: &UpdateTeamFields) -> Result<(), TeamUpdateError> {
    for (name, amount) in [
        ("max_budget", fields.max_budget),
        ("team_member_budget", fields.team_member_budget),
        ("soft_budget", fields.soft_budget),
    ] {
        validate_budget(name, amount.map(|value| amounts::Amount::Finite(value.0)))?;
    }
    Ok(())
}

pub fn validate_budget_limits(
    fields: &UpdateTeamFields,
    settings: &BudgetResetSettings,
    clocks: ResetClocks<'_>,
    database: &TimeZoneDatabase,
) -> Result<(), TeamUpdateError> {
    let status = StatusCode::BAD_REQUEST;
    for duration in [
        fields.budget_duration.as_deref(),
        fields.team_member_budget_duration.as_deref(),
    ] {
        validate_budget_duration(duration, status, settings, clocks, database)?;
    }
    let Some(configs) = fields.model_max_budget.as_ref() else {
        return Ok(());
    };
    let mapped: BTreeMap<String, ModelBudgetConfig<'_>> = configs
        .iter()
        .map(|(model, config)| {
            (
                model.clone(),
                ModelBudgetConfig {
                    max_budget: config
                        .max_budget
                        .map(|value| amounts::Amount::Finite(value.0)),
                    budget_duration: config.budget_duration.as_deref(),
                    tpm_limit: config.tpm_limit,
                    rpm_limit: config.rpm_limit,
                },
            )
        })
        .collect();
    validate_team_model_max_budget(Some(&mapped), settings, clocks, database)?;
    Ok(())
}

// keep_soft_below_max then keep_max_above_soft, each reading the stored counterpart for an unset value
pub fn check_budget_pair(
    fields: &UpdateTeamFields,
    existing: &LiteLLMTeamTable,
) -> Result<(), TeamUpdateError> {
    if let Some(soft) = fields.soft_budget {
        let cap = fields
            .max_budget
            .or_else(|| existing.fields.base.max_budget.map(Amount));
        if let Some(max) = cap
            && soft.0 >= max.0
        {
            return Err(TeamUpdateError::http(
                400,
                &format!(
                    "soft_budget ({}) must be strictly lower than max_budget ({})",
                    soft.0, max.0
                ),
            ));
        }
    }
    if let Some(max) = fields.max_budget {
        let soft = fields
            .soft_budget
            .or_else(|| existing.fields.base.soft_budget.map(Amount));
        if let Some(soft) = soft
            && max.0 <= soft.0
        {
            return Err(TeamUpdateError::http(
                400,
                &format!(
                    "max_budget ({}) must be strictly greater than soft_budget ({})",
                    max.0, soft.0
                ),
            ));
        }
    }
    Ok(())
}

#[must_use]
pub fn member_fields_supplied(updated_kv: &BTreeMap<String, JsonData>) -> BTreeSet<String> {
    TEAM_MEMBER_FIELDS
        .iter()
        .filter(|field| updated_kv.contains_key(**field))
        .map(|field| (*field).to_owned())
        .collect()
}

#[must_use]
pub fn writes_metadata_backed_field(updated_kv: &BTreeMap<String, JsonData>) -> bool {
    PREMIUM_METADATA_FIELDS
        .iter()
        .chain(METADATA_FIELDS.iter())
        .any(|field| updated_kv.contains_key(*field))
}

#[must_use]
pub fn member_budget_limits(fields: &UpdateTeamFields) -> MemberBudgetLimits {
    MemberBudgetLimits {
        team_member_budget: fields.team_member_budget,
        team_member_rpm_limit: fields.team_member_rpm_limit,
        team_member_tpm_limit: fields.team_member_tpm_limit,
        team_member_budget_duration: fields.team_member_budget_duration.clone(),
    }
}

// Server-owned keys never reach the validator, whichever dict they arrived in.
pub fn strip_submitted_metadata(updated_kv: &mut BTreeMap<String, JsonData>) {
    if let Some(metadata) = updated_kv.get_mut("metadata") {
        // ast-grep-ignore: no-long-names
        strip_system_managed_metadata_keys(metadata);
    }
}

// The stored metadata the validator sees: the server-owned budget id is invisible to it.
#[must_use]
pub fn stored_metadata(existing: &LiteLLMTeamTable) -> Option<JsonData> {
    let stored = existing.fields.base.metadata.as_ref()?;
    let mut value = JsonData::Object(stored.clone());
    // ast-grep-ignore: no-long-names
    strip_system_managed_metadata_keys(&mut value);
    Some(value)
}

#[must_use]
pub fn metadata_of(updated_kv: &BTreeMap<String, JsonData>) -> JsonData {
    updated_kv
        .get("metadata")
        .cloned()
        .unwrap_or(JsonData::Null)
}

// A submitted dict gets the stored server id back after the callback saw it stripped.
pub fn restore_system_metadata(
    updated_kv: &mut BTreeMap<String, JsonData>,
    existing: &LiteLLMTeamTable,
) {
    let Some(stored) = existing.fields.base.metadata.as_ref() else {
        return;
    };
    let Some(JsonData::Object(submitted)) = updated_kv.get_mut("metadata") else {
        return;
    };
    if let Some(value) = stored.get(TEAM_MEMBER_BUDGET_ID) {
        submitted.insert(TEAM_MEMBER_BUDGET_ID.to_owned(), value.clone());
    }
}

pub fn move_metadata_fields(
    updated_kv: &mut BTreeMap<String, JsonData>,
) -> Result<(), TeamUpdateError> {
    update_metadata_fields(updated_kv)?;
    Ok(())
}

pub fn fill_model_max_budget(updated_kv: &mut BTreeMap<String, JsonData>) {
    if matches!(updated_kv.get("model_max_budget"), Some(JsonData::Null)) {
        updated_kv.insert(
            "model_max_budget".to_owned(),
            JsonData::Object(BTreeMap::new()),
        );
    }
}

// _encrypt_callback_vars logs and keeps the plaintext values when the cipher cannot seal one.
pub fn encrypt_metadata(
    updated_kv: &mut BTreeMap<String, JsonData>,
    effects: &dyn TeamUpdateEffects,
) {
    let Some(metadata) = updated_kv.get_mut("metadata") else {
        return;
    };
    if matches!(metadata, JsonData::Null) {
        return;
    }
    if let Err(error) = effects.encrypt_callback_vars(metadata) {
        tracing::warn!(
            error = %error.message(),
            "Error encrypting callback vars - proceeding with unencrypted values"
        );
    }
}

pub fn dump_router_settings(
    updated_kv: &mut BTreeMap<String, JsonData>,
) -> Result<(), TeamUpdateError> {
    let Some(router_settings) = updated_kv.get_mut("router_settings") else {
        return Ok(());
    };
    if matches!(router_settings, JsonData::Null) {
        return Ok(());
    }
    *router_settings = JsonData::String(write::safe_dump_router_settings(router_settings)?);
    Ok(())
}

#[must_use]
pub fn supplied_kv(
    request: &UpdateTeamRequest,
) -> Result<BTreeMap<String, JsonData>, TeamUpdateError> {
    match request.supplied()? {
        JsonData::Object(fields) => Ok(fields),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => Err(TeamUpdateError::plain(
            "the supplied team request is not a JSON object",
        )),
    }
}

// B802's production membership tables and backfill, for the route that owns the server store.
#[cfg_attr(test, mutants::skip)]
pub async fn backfill_member_budget_rows(
    store: &Arc<PostgresStore>,
    team_id: &str,
    roster: &[Member],
    budget_id: &str,
) -> Result<(), TeamUpdateError> {
    let tables = PostgresMemberBudgetTables {
        store: Arc::clone(store),
    };
    let members: Vec<RosterMember<'_>> = roster.iter().map(RosterMember::Typed).collect();
    // ast-grep-ignore: no-long-names
    backfill_team_member_budget_entries(&tables, team_id, &members, budget_id)
        .await
        .map_err(TeamUpdateError::from)
}
