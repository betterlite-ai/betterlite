use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::WritePorts;
use betterlite_db::key_user_writes::retry::{
    FailureEvent, FailureFuture, FailureSink, SystemWriteClock,
};
use betterlite_db::migration_ledger::lock::{LockError, SystemJitter};
use betterlite_db::team_rows::member::BudgetLimitEntry;
use betterlite_db::tool_spend::TokioPause;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::key_fields::decode::decode_group;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::access_group_sync::key::postgres::PostgresKeyMembership;
use betterlite_server_management::key_policy_fields::KeyClock;
use betterlite_server_management::object_permissions::error::ObjectPermissionError;
use betterlite_server_management::user_management::fields::Fields;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::future::ready;

use super::Session;
use crate::key_persistence::error::KeyPersistenceError;
use crate::key_persistence::generation::generate_key_helper_fn;
use crate::key_persistence::input::{ArgsMap, GenerateKeyInput, RequestType, TableName};
use crate::key_persistence::settings::{KeyPersistenceSettings, KeyPersistenceState};

#[derive(Debug, thiserror::Error)]
pub(crate) enum WriteError {
    #[error(transparent)]
    Input(#[from] DecodeError),
    #[error(transparent)]
    Permission(#[from] ObjectPermissionError),
    #[error(transparent)]
    Random(#[from] LockError),
    #[error(transparent)]
    Persist(#[from] KeyPersistenceError),
}

impl FailureSink for Session<'_> {
    fn record(&self, event: FailureEvent<'_>) -> FailureFuture<'_> {
        tracing::error!(error = %event.error, "SCIM user insert failed");
        Box::pin(ready(()))
    }
}

// B056 has applied internal user defaults before invoking this port.
#[derive(Deserialize)]
struct Account {
    user_id: String,
    user_email: Option<String>,
    user_alias: Option<String>,
    user_role: String,
    team_id: Option<String>,
    object_permission_id: Option<String>,
    sso_user_id: Option<String>,
    models: Option<Vec<String>>,
    spend: Option<Amount>,
    allowed_cache_controls: Option<Vec<JsonData>>,
    mcp_rpm_limit: Option<BTreeMap<String, i64>>,
    tag_rpm_limit: Option<BTreeMap<String, i64>>,
    budget_limits: Option<Vec<BudgetLimitEntry>>,
    budget_fallbacks: Option<BTreeMap<String, Vec<String>>>,
    max_budget: Option<Amount>,
    metadata: Fields,
    max_parallel_requests: Option<i64>,
    rpm_limit: Option<i64>,
    tpm_limit: Option<i64>,
    budget_duration: Option<String>,
    model_max_budget: Option<Fields>,
    model_tpm_limit: Option<Fields>,
    model_rpm_limit: Option<Fields>,
    guardrails: Option<Vec<String>>,
    policies: Option<Vec<String>>,
    prompts: Option<Vec<String>>,
}

impl Account {
    fn apply(self, input: &mut GenerateKeyInput) {
        input.request_type = RequestType::User;
        input.table_name = Some(TableName::User);
        input.user_id = Some(self.user_id);
        input.user_alias = self.user_alias;
        input.user_email = self.user_email;
        input.user_role = Some(self.user_role);
        input.sso_user_id = self.sso_user_id;
        input.team_id = self.team_id;
        input.object_permission_id = self.object_permission_id;
        input.metadata = ArgsMap(Some(self.metadata));
        input.models = self.models.unwrap_or_default();
        input.spend = self.spend.map(|amount| amount.0).unwrap_or_default();
        input.allowed_cache_controls = self.allowed_cache_controls.unwrap_or_default();
        input.mcp_rpm_limit = self.mcp_rpm_limit;
        input.tag_rpm_limit = self.tag_rpm_limit;
        input.budget_limits = self.budget_limits;
        input.budget_fallbacks = self.budget_fallbacks;
        input.max_budget = self.max_budget.map(|amount| amount.0);
        input.max_parallel_requests = self.max_parallel_requests;
        input.rpm_limit = self.rpm_limit;
        input.tpm_limit = self.tpm_limit;
        input.budget_duration = self.budget_duration;
        input.model_max_budget = ArgsMap(self.model_max_budget);
        input.model_tpm_limit = self.model_tpm_limit;
        input.model_rpm_limit = self.model_rpm_limit;
        input.guardrails = self.guardrails;
        input.policies = self.policies;
        input.prompts = self.prompts;
    }
}

pub(super) async fn insert(session: &Session<'_>, fields: &Fields) -> Result<Fields, WriteError> {
    let config = &session.service.state.config;
    let mut input = GenerateKeyInput::default();
    decode_group::<Account>(fields)?.apply(&mut input);
    let jitter = SystemJitter::try_new()?;
    let ports = WritePorts {
        clock: &SystemWriteClock,
        jitter: &jitter,
        pause: &TokioPause,
        sink: session,
    };
    let zones = TimeZoneDatabase::from_env();
    let clock = KeyClock {
        now: Utc::now(),
        reset: &config.sections.budget_reset,
        database: &zones,
    };
    let cipher = StoredCipher {
        settings: config.general_settings.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    };
    let state = KeyPersistenceState {
        database: Some(session.store),
        models: None,
        configured: None,
        membership: &PostgresKeyMembership { client: None },
        cache: session.invalidation,
        settings: &KeyPersistenceSettings::from_config(config),
        ports,
        clock,
    };
    Ok(Box::pin(generate_key_helper_fn(&state, &input, &cipher, &OsNonces)).await?)
}
