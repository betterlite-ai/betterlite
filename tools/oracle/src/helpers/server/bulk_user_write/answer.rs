use std::collections::{BTreeMap, BTreeSet};

use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredCipher};
use betterlite_server::key_persistence::metadata::{
    MetadataLimits as ServerMetadataLimits, metadata_json_with_limits,
};
use betterlite_server_management::bulk_user_write::assignments::{assignments_by_team, row_teams};
use betterlite_server_management::bulk_user_write::contracts::{
    PendingUser, PreparedUser, TeamWrite, UserCreateData,
};
use betterlite_server_management::bulk_user_write::error::BulkWriteError;
use betterlite_server_management::bulk_user_write::error_message::{Failure, error_message};
use betterlite_server_management::bulk_user_write::payload::user_create_payload;
use betterlite_server_management::bulk_user_write::ports::{MetadataFold, MetadataLimits};
use betterlite_server_management::bulk_user_write::user_row::UserRow;
use betterlite_server_management::key_policy_fields::{KeyClock, zulu_datetime};
use betterlite_server_management::user_contracts::bulk_new::BulkNewUserItem;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use secrecy::SecretString;
use serde_json::{Value, json};

use super::types::{FailureInput, FailureKind, Function, Input, UserInput, WriteInput, failure};

const FROZEN_NOW: &str = "2026-05-01T10:00:00.123456Z";
const SIGNING_KEY: &str = "b1201-oracle-signing-key";

pub(super) fn answer(input: &Input) -> HelperResult {
    match input.function {
        Function::Payload => payloads(input),
        Function::Assignments => assignments(input),
        Function::RowTeams => row_teams_answer(input),
        Function::ErrorMessage => messages(input),
    }
}

fn payloads(input: &Input) -> HelperResult {
    let now = DateTime::parse_from_rfc3339(FROZEN_NOW)
        .map_err(|error| failure("ClockError", error))?
        .with_timezone(&Utc);
    let reset = BudgetResetSettings::default();
    let database = TimeZoneDatabase::none();
    let clock = KeyClock {
        now,
        reset: &reset,
        database: &database,
    };
    let fold = LimitsFold;
    let created = prepared_users(&input.users)?;
    let mut answers = Vec::with_capacity(created.len());
    for prepared in &created {
        let payload = user_create_payload(prepared, clock, &fold)
            .map_err(|error| failure("ValueError", error))?;
        answers.push(payload_json(&payload)?);
    }
    Ok(json!({"payloads": answers}))
}

fn payload_json(payload: &UserCreateData) -> Result<Value, Box<HelperError>> {
    let metadata: JsonData =
        serde_json::from_str(&payload.metadata).map_err(|error| failure("ValueError", error))?;
    let model_max_budget: JsonData = serde_json::from_str(&payload.model_max_budget)
        .map_err(|error| failure("ValueError", error))?;
    Ok(json!({
        "user_id": payload.user_id,
        "user_email": payload.user_email,
        "user_alias": payload.user_alias,
        "user_role": payload.user_role,
        "team_id": payload.team_id,
        "max_budget": payload.max_budget,
        "spend": payload.spend,
        "models": payload.models,
        "metadata": metadata,
        "max_parallel_requests": payload.max_parallel_requests,
        "tpm_limit": payload.tpm_limit,
        "rpm_limit": payload.rpm_limit,
        "budget_duration": payload.budget_duration,
        "budget_reset_at": payload.budget_reset_at.map(zulu_datetime),
        "allowed_cache_controls": payload.allowed_cache_controls,
        "sso_user_id": payload.sso_user_id,
        "object_permission_id": payload.object_permission_id,
        "teams": payload.teams,
        "model_max_budget": model_max_budget,
    }))
}

fn assignments(input: &Input) -> HelperResult {
    let created = prepared_users(&input.users)?;
    let grouped = assignments_by_team(&created);
    let mut teams = Vec::with_capacity(grouped.len());
    for (team_id, members) in grouped {
        teams.push(json!({"team_id": team_id, "members": members}));
    }
    Ok(json!({"teams": teams}))
}

fn row_teams_answer(input: &Input) -> HelperResult {
    let created = prepared_users(&input.users)?;
    let writes = team_writes(&input.writes);
    let mut results = Vec::with_capacity(created.len());
    for user in &created {
        let (landed, failures) =
            row_teams(user, &writes).map_err(|error| failure("ValueError", error))?;
        results.push(json!({"landed": landed, "failures": failures}));
    }
    Ok(json!({"results": results}))
}

fn messages(input: &Input) -> HelperResult {
    let mut texts = Vec::with_capacity(input.failures.len());
    for input_failure in &input.failures {
        texts.push(message_text(input_failure)?);
    }
    Ok(json!({"messages": texts}))
}

fn message_text(input: &FailureInput) -> Result<String, Box<HelperError>> {
    match input.kind {
        FailureKind::Http => {
            let detail: JsonData = serde_json::from_value(input.detail.clone())
                .map_err(|error| failure("ValueError", error))?;
            Ok(error_message(Failure::Http(&detail)))
        }
        FailureKind::Other => {
            let Value::String(text) = &input.detail else {
                return Err(failure(
                    "ValueError",
                    "an other failure carries its message as a string",
                ));
            };
            Ok(error_message(Failure::Other(text.as_str())))
        }
    }
}

fn prepared_users(users: &[UserInput]) -> Result<Vec<PreparedUser>, Box<HelperError>> {
    let mut prepared = Vec::with_capacity(users.len());
    for user in users {
        prepared.push(prepared_user(user)?);
    }
    Ok(prepared)
}

fn prepared_user(user: &UserInput) -> Result<PreparedUser, Box<HelperError>> {
    let row = UserRow::from_value(&user.row).map_err(|error| failure("ValueError", error))?;
    let request = BulkNewUserItem::from_value(&json!({"user_id": user.user_id}))
        .map_err(|error| failure("ValueError", error))?;
    Ok(PreparedUser {
        pending: PendingUser {
            index: user.index,
            request,
            user_id: user.user_id.clone(),
            teams: user.teams.clone(),
        },
        row,
    })
}

fn team_writes(writes: &[WriteInput]) -> IndexMap<String, TeamWrite> {
    let mut grouped = IndexMap::new();
    for write in writes {
        grouped.insert(
            write.team_id.clone(),
            TeamWrite {
                team_id: write.team_id.clone(),
                after: Vec::new(),
                added: write.added.iter().cloned().collect::<BTreeSet<String>>(),
                failed: write.failed.clone(),
            },
        );
    }
    grouped
}

struct LimitsFold;

impl MetadataFold for LimitsFold {
    fn metadata_json(
        &self,
        metadata: Option<&BTreeMap<String, JsonData>>,
        limits: MetadataLimits<'_>,
    ) -> Result<String, BulkWriteError> {
        let cipher = StoredCipher {
            settings: CipherSettings {
                signing_key: Some(SecretString::from(SIGNING_KEY)),
                algorithm: Algorithm::Aes256Gcm,
            },
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        };
        let forwarded = ServerMetadataLimits {
            model_rpm_limit: limits.model_rpm_limit,
            model_tpm_limit: limits.model_tpm_limit,
            mcp_rpm_limit: limits.mcp_rpm_limit,
            tag_rpm_limit: limits.tag_rpm_limit,
            guardrails: limits.guardrails,
            policies: limits.policies,
            prompts: limits.prompts,
        };
        metadata_json_with_limits(metadata, forwarded, &cipher).map_err(|error| {
            BulkWriteError::Payload {
                message: error.to_string(),
            }
        })
    }
}
