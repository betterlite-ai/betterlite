use std::collections::BTreeMap;

use betterlite_core::budget_reset::compute_budget_reset_at;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_server_base::key_fields::values::Amount;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

use super::contracts::{PreparedUser, UserCreateData};
use super::error::BulkWriteError;
use super::ports::{MetadataFold, MetadataLimits};
use super::user_row::UserRow;
use crate::key_policy_fields::KeyClock;

// _user_create_payload: the one row create_many takes, every JSON column already serialized
pub fn user_create_payload(
    prepared: &PreparedUser,
    clock: KeyClock<'_>,
    metadata: &dyn MetadataFold,
) -> Result<UserCreateData, BulkWriteError> {
    let row = &prepared.row;
    let metadata_json = metadata.metadata_json(
        row.metadata.as_ref().map(|payload| &payload.0),
        metadata_limits(row),
    )?;
    Ok(UserCreateData {
        user_id: row.user_id.clone(),
        user_email: row.user_email.clone(),
        user_alias: row.user_alias.clone(),
        user_role: row.user_role,
        team_id: row.team_id.clone(),
        max_budget: row.max_budget,
        spend: row.spend.unwrap_or(Amount(Decimal::ZERO)),
        models: row.models.clone().unwrap_or_default(),
        metadata: metadata_json,
        max_parallel_requests: row.max_parallel_requests,
        tpm_limit: row.tpm_limit,
        rpm_limit: row.rpm_limit,
        budget_duration: row.budget_duration.clone(),
        budget_reset_at: reset_at(row.budget_duration.as_deref(), clock)?,
        allowed_cache_controls: row.allowed_cache_controls.clone().unwrap_or_default(),
        sso_user_id: row.sso_user_id.clone(),
        object_permission_id: row.object_permission_id.clone(),
        teams: prepared
            .pending
            .teams
            .iter()
            .map(|team| team.team_id.clone())
            .collect(),
        model_max_budget: model_max_budget_json(row.model_max_budget.as_ref())?,
    })
}

fn metadata_limits(row: &UserRow) -> MetadataLimits<'_> {
    MetadataLimits {
        model_rpm_limit: row.model_rpm_limit.as_ref().map(|payload| &payload.0),
        model_tpm_limit: row.model_tpm_limit.as_ref().map(|payload| &payload.0),
        mcp_rpm_limit: row.mcp_rpm_limit.as_ref(),
        tag_rpm_limit: row.tag_rpm_limit.as_ref(),
        guardrails: row.guardrails.as_deref(),
        policies: row.policies.as_deref(),
        prompts: row.prompts.as_deref(),
    }
}

// only a truthy budget_duration asks B2317 for a reset time; empty and null store none
fn reset_at(
    budget_duration: Option<&str>,
    clock: KeyClock<'_>,
) -> Result<Option<DateTime<Utc>>, BulkWriteError> {
    let Some(spec) = budget_duration.filter(|spec| !spec.is_empty()) else {
        return Ok(None);
    };
    match compute_budget_reset_at(spec, clock.reset, clock.now, clock.database) {
        Ok(reset) => Ok(Some(reset.instant)),
        Err(error) => Err(BulkWriteError::Payload {
            message: error.to_string(),
        }),
    }
}

// json.dumps(row.model_max_budget) for a truthy mapping, "{}" for an empty or absent one
fn model_max_budget_json(value: Option<&Payload>) -> Result<String, BulkWriteError> {
    match value {
        Some(payload) if !payload.0.is_empty() => match serde_json::to_string(payload) {
            Ok(text) => Ok(text),
            Err(error) => Err(BulkWriteError::Payload {
                message: error.to_string(),
            }),
        },
        Some(_) | None => Ok("{}".to_owned()),
    }
}

// _default_member_budget_id: a falsey metadata blob or a non-string id gives None, an empty string counts
pub fn default_member_budget_id(metadata: Option<&BTreeMap<String, JsonData>>) -> Option<String> {
    let stored = metadata?;
    if stored.is_empty() {
        return None;
    }
    if let Some(JsonData::String(budget_id)) = stored.get("team_member_budget_id") {
        return Some(budget_id.clone());
    }
    None
}
