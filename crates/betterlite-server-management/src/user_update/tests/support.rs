use std::collections::BTreeMap;
use std::str::FromStr as _;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::password_policy::Settings as PolicySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::user_update::Settings as Defaults;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_repository::table::TokenValue;
use betterlite_db::key_repository::table::columns::TokenSqlType;
use betterlite_db::key_user_writes::columns::{UserColumn, UserWrite};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredCipher};
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde_json::Number;

use crate::key_create_caller::CreateCaller;
use crate::key_patch_fields::Row;
use crate::password_policy::error::PasswordError;
use crate::proxy_request_contracts::user::UpdateUserRequest;
use crate::ui_sessions::error::UiSessionError;
use crate::ui_sessions::ports::{BreachScreening, PasswordHashing};
use crate::user_update::effects::UserUpdateEffects;
use crate::user_update::error::UserUpdateError;
use crate::user_update::service::{UpdateCaller, UpdateSettings, update_single_user};
use crate::user_update::store::{PostgresUserUpdates, WriteFieldsError};
use crate::user_update::tests::fixtures::Scripted;

pub(crate) fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .expect("a fixed instant")
        .with_timezone(&Utc)
}

pub(crate) fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("a JSON fixture")
}

pub(crate) fn parse(text: &str) -> UpdateUserRequest {
    UpdateUserRequest::from_value(&json(text)).expect("the request decodes")
}

pub(crate) fn row(text: &str) -> LiteLLMUserTable {
    serde_json::from_str(text).expect("a user row")
}

pub(crate) fn admin() -> CreateCaller {
    CreateCaller {
        user_id: Some(String::from("admin")),
        user_role: Some(UserRole::ProxyAdmin),
        team_id: None,
        is_session_token: false,
        max_budget: None,
        user_max_budget: None,
        token: None,
        api_key: None,
        metadata: None,
        team_metadata: None,
        team_service_account: false,
    }
}

pub(crate) fn internal(user_id: &str) -> CreateCaller {
    CreateCaller {
        user_id: Some(user_id.to_owned()),
        user_role: Some(UserRole::InternalUser),
        team_id: None,
        is_session_token: false,
        max_budget: None,
        user_max_budget: None,
        token: None,
        api_key: None,
        metadata: None,
        team_metadata: None,
        team_service_account: false,
    }
}

pub(crate) async fn execute(
    request: &UpdateUserRequest,
    caller: &CreateCaller,
    config: &Defaults,
    changed_by: Option<&str>,
    effects: &dyn UserUpdateEffects,
) -> Result<JsonData, UserUpdateError> {
    let reset = BudgetResetSettings::default();
    let zones = TimeZoneDatabase::from_env();
    update_single_user(
        request,
        &UpdateCaller {
            caller,
            changed_by,
            password_prevalidated: false,
        },
        &UpdateSettings {
            config,
            budget_reset: &reset,
            now: now(),
            database: &zones,
        },
        effects,
    )
    .await
}

pub(crate) async fn run(
    text: &str,
    caller: &CreateCaller,
    effects: &Scripted,
) -> Result<JsonData, UserUpdateError> {
    run_changed_by(text, caller, effects, None).await
}

pub(crate) async fn run_changed_by(
    text: &str,
    caller: &CreateCaller,
    effects: &Scripted,
    changed_by: Option<&str>,
) -> Result<JsonData, UserUpdateError> {
    let config = Defaults::default();
    execute(&parse(text), caller, &config, changed_by, effects).await
}

pub(crate) async fn run_with(
    request: &UpdateUserRequest,
    caller: &CreateCaller,
    config: &Defaults,
    effects: &Scripted,
) -> Result<JsonData, UserUpdateError> {
    execute(request, caller, config, None, effects).await
}

pub(crate) fn auth(fields: &[(&str, &str)]) -> UserAPIKeyAuth {
    let input: BTreeMap<String, JsonData> = fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), JsonData::String((*value).to_owned())))
        .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(input)).expect("a key auth")
}

pub(crate) fn cipher() -> StoredCipher<OsNonces, TracingDiagnostics> {
    StoredCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from("b792-signing-key")),
            algorithm: Algorithm::Aes256Gcm,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

struct NoHashing;

#[async_trait]
impl PasswordHashing for NoHashing {
    async fn hash_password(&self, _password: &SecretString) -> Result<String, UiSessionError> {
        Ok(String::from("hashed"))
    }

    async fn verify_password(&self, _password: &SecretString, _stored: &str) -> bool {
        false
    }
}

struct NoBreach;

#[async_trait]
impl BreachScreening for NoBreach {
    async fn validate_password_not_breached(
        &self,
        _password: &SecretString,
    ) -> Result<(), PasswordError> {
        Ok(())
    }
}

struct NoSpawner;

impl AuditTaskSpawner for NoSpawner {
    fn spawn(&self, _task: AuditCallbackFuture) {}
}

// The server's user-write mapping, rebuilt here because the binary crate is not a test dependency.
fn test_write(row: &Row) -> Result<UserWrite, WriteFieldsError> {
    let mut fields = BTreeMap::new();
    for (name, value) in row {
        let column = user_column(name).ok_or_else(|| WriteFieldsError::Mapping {
            source: Box::from(format!("unknown user field {name}")),
        })?;
        let definition = column.definition();
        fields.insert(
            column,
            write_value(definition.name, definition.sql_type, value).map_err(|error| {
                WriteFieldsError::Mapping {
                    source: Box::from(error),
                }
            })?,
        );
    }
    Ok(UserWrite(fields))
}

fn user_column(name: &str) -> Option<UserColumn> {
    [
        UserColumn::UserId,
        UserColumn::UserAlias,
        UserColumn::TeamId,
        UserColumn::SsoUserId,
        UserColumn::OrganizationId,
        UserColumn::ObjectPermissionId,
        UserColumn::Password,
        UserColumn::PasswordResetRequired,
        UserColumn::LastBreachCheckAt,
        UserColumn::Teams,
        UserColumn::UserRole,
        UserColumn::MaxBudget,
        UserColumn::Spend,
        UserColumn::UserEmail,
        UserColumn::Models,
        UserColumn::Metadata,
        UserColumn::MaxParallelRequests,
        UserColumn::TpmLimit,
        UserColumn::RpmLimit,
        UserColumn::BudgetDuration,
        UserColumn::BudgetResetAt,
        UserColumn::AllowedCacheControls,
        UserColumn::Policies,
        UserColumn::ModelSpend,
        UserColumn::ModelMaxBudget,
        UserColumn::CreatedAt,
        UserColumn::UpdatedAt,
    ]
    .into_iter()
    .find(|column| column.definition().name == name)
}

fn write_value(
    field: &'static str,
    sql_type: TokenSqlType,
    value: &JsonData,
) -> Result<TokenValue, String> {
    match (sql_type, value) {
        (_, JsonData::Null) => Ok(TokenValue::Null),
        (TokenSqlType::Text, JsonData::String(text)) => Ok(TokenValue::Text(text.clone())),
        (TokenSqlType::Boolean, JsonData::Bool(flag)) => Ok(TokenValue::Bool(*flag)),
        (TokenSqlType::BigInt, JsonData::Number(number)) => integer_value(field, number),
        (TokenSqlType::DoublePrecision, JsonData::Number(number)) => decimal_value(field, number),
        (TokenSqlType::Json, payload) => Ok(TokenValue::Json(payload.clone())),
        (TokenSqlType::Timestamp, JsonData::String(text)) => timestamp_value(field, text),
        (TokenSqlType::TextArray, JsonData::Array(items)) => text_array_value(field, items),
        (
            TokenSqlType::Text
            | TokenSqlType::Boolean
            | TokenSqlType::BigInt
            | TokenSqlType::DoublePrecision
            | TokenSqlType::Timestamp
            | TokenSqlType::TextArray,
            _,
        ) => Err(format!("the {field} value does not fit its column")),
    }
}

fn integer_value(field: &str, number: &Number) -> Result<TokenValue, String> {
    number
        .as_i64()
        .map(TokenValue::Integer)
        .ok_or_else(|| format!("the {field} value does not fit its column"))
}

fn decimal_value(field: &str, number: &Number) -> Result<TokenValue, String> {
    Decimal::from_str(&number.to_string())
        .map(TokenValue::Number)
        .map_err(|_error| format!("the {field} value does not fit its column"))
}

fn timestamp_value(field: &str, text: &str) -> Result<TokenValue, String> {
    DateTime::parse_from_rfc3339(text)
        .map(Timestamp::Aware)
        .map(TokenValue::Timestamp)
        .map_err(|_error| format!("the {field} value does not fit its column"))
}

fn text_array_value(field: &str, items: &[JsonData]) -> Result<TokenValue, String> {
    let mut texts = Vec::with_capacity(items.len());
    for item in items {
        let JsonData::String(text) = item else {
            return Err(format!("the {field} value does not fit its column"));
        };
        texts.push(text.clone());
    }
    Ok(TokenValue::TextArray(texts))
}

// The production effects over an optional database; a case that reaches no store runs with None.
pub(crate) fn postgres_effects(store: Option<PostgresStore>) -> PostgresUserUpdates {
    PostgresUserUpdates {
        store: store.map(Arc::new),
        policy: PolicySettings::default(),
        hashing: Arc::new(NoHashing),
        breach: Arc::new(NoBreach),
        flags: FeatureFlags {
            otel_v2_enabled: false,
        },
        cipher: cipher(),
        availability: Availability::default(),
        sessions: None,
        caller_auth: auth(&[
            ("user_id", "admin"),
            ("user_role", "proxy_admin"),
            ("token", "sk-admin"),
        ]),
        changed_by: None,
        audit: None,
        audit_spawner: Arc::new(NoSpawner),
        caller: CallerIdentity::default(),
        proxy_admin_name: None,
        invalidation: None,
        spend_layers: None,
        spend_batch: Arc::new(SpendCounterScope::default()),
        new_user_id: Arc::new(|| String::from("00000000-0000-4000-8000-000000000002")),
        write_fields: test_write,
    }
}
