use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_identity::roles::Role as AccountRole;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_server_base::audit_events::enums::AuditTable;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::coordination_redis_routes::audit::{
    AuditAdmission, COORDINATION_REDIS_OBJECT_ID, CoordinationRedisAudit,
    CoordinationRedisAuditEntry,
};
use betterlite_server_ops::coordination_redis_routes::database::GeneralSettingsRows;
use betterlite_server_ops::coordination_redis_routes::invalidation::GeneralSettingsInvalidation;
use betterlite_server_ops::coordination_redis_routes::probe::{
    DisposableRedis, DisposableRedisFactory, ProbeFailure,
};
use betterlite_server_ops::coordination_redis_routes::settings::{
    CoordinationSettings, SettingsDecodeError, SettingsFailure, ValidationFailure,
};
use betterlite_server_ops::coordination_redis_routes::state::CoordinationRedisRoutesState;
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};

use super::{Call, Probe, Role};

pub(super) const REDACTED: &str = "***REDACTED***";

pub(super) struct World {
    settings: Arc<CaseSettings>,
    pub(super) database: Option<Arc<CaseDatabase>>,
    pub(super) invalidation: Arc<CountInvalidation>,
    pub(super) probe: Arc<CaseProbe>,
    pub(super) audit: Arc<RecordingAudit>,
    config: Arc<ProxyConfigState>,
    environment: Arc<BTreeMap<String, String>>,
}

impl World {
    pub(super) fn build(call: &Call) -> Self {
        let db = call.db.unwrap_or(true);
        let persisted = if db { call.persisted_row.clone() } else { None };
        let current = persisted
            .as_ref()
            .and_then(|row| row.get("coordination_redis"))
            .filter(|block| block.is_object())
            .or_else(|| {
                call.file_general_settings
                    .get("coordination_redis")
                    .filter(|block| block.is_object())
            })
            .cloned();
        let mut config = ProxyConfigState::new(
            PathBuf::from("/config.yaml"),
            call.store_model_in_db.unwrap_or(true),
        );
        config
            .general_settings
            .load_yaml(call.file_general_settings.clone());
        Self {
            settings: Arc::new(CaseSettings { current }),
            database: if db {
                Some(Arc::new(CaseDatabase::new(persisted)))
            } else {
                None
            },
            invalidation: Arc::new(CountInvalidation {
                calls: AtomicUsize::new(0),
            }),
            probe: Arc::new(CaseProbe {
                plan: call.probe,
                message: call.probe_message.clone().unwrap_or_default(),
                counters: Arc::new(ProbeCounters::default()),
            }),
            audit: Arc::new(RecordingAudit {
                enabled: call.audit.unwrap_or(true),
                entries: Mutex::new(Vec::new()),
            }),
            config: Arc::new(config),
            environment: Arc::new(call.environment.clone()),
        }
    }

    pub(super) fn state(&self) -> CoordinationRedisRoutesState {
        let settings: Arc<dyn CoordinationSettings> = Arc::clone(&self.settings);
        let database = match &self.database {
            Some(database) => {
                let rows: Arc<dyn GeneralSettingsRows> = Arc::clone(database);
                Some(rows)
            }
            None => None,
        };
        let invalidation: Arc<dyn GeneralSettingsInvalidation> = Arc::clone(&self.invalidation);
        let probe: Arc<dyn DisposableRedisFactory> = Arc::clone(&self.probe);
        let audit: Arc<dyn CoordinationRedisAudit> = Arc::clone(&self.audit);
        CoordinationRedisRoutesState {
            settings,
            database,
            invalidation,
            probe,
            audit,
            config: Arc::clone(&self.config),
            cache_is_redis: false,
            environment: Arc::clone(&self.environment),
        }
    }
}

// The caller: a proxy admin or its view-only role, with user_api_key_dict's key fields.
pub(super) fn context(role: Role) -> Result<AuthContext, Box<HelperError>> {
    let (account, key_role) = match role {
        Role::ProxyAdmin => (AccountRole::PlatformAdmin, "proxy_admin"),
        Role::ProxyAdminViewer => (AccountRole::PlatformViewer, "proxy_admin_viewer"),
    };
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String("oracle".to_owned()));
    fields.insert(
        "user_role".to_owned(),
        JsonData::String(key_role.to_owned()),
    );
    fields.insert(
        "api_key".to_owned(),
        JsonData::String("sk-hashed-value".to_owned()),
    );
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()?;
    let value = json!({
        "principal_type": "human",
        "subject": "caller",
        "auth_method": "api_key",
        "roles": [account],
    });
    let mut principal: Principal = serde_json::from_value(value).or_value_error()?;
    principal.source_key = SourceKey(Some(key));
    Ok(AuthContext { principal })
}

// One key-value projection over a settings block, for redacted values and for the audit mask.
fn projected(
    settings: Option<&JsonValue>,
    project: fn(&str, &JsonValue) -> JsonValue,
) -> JsonValue {
    let Some(members) = settings.and_then(JsonValue::as_object) else {
        return JsonValue::Object(BTreeMap::new().into_iter().collect());
    };
    let mut redacted = BTreeMap::new();
    for (key, value) in members {
        redacted.insert(key.clone(), project(key, value));
    }
    JsonValue::Object(redacted.into_iter().collect())
}

fn redact_value(key: &str, value: &JsonValue) -> JsonValue {
    if matches!(key, "password" | "sentinel_password" | "url") && !value.is_null() {
        return JsonValue::String(REDACTED.to_owned());
    }
    value.clone()
}

// B1652's settings helpers, with the same merge, redaction, masking and scrub rules as LiteLLM.
struct CaseSettings {
    current: Option<JsonValue>,
}

#[async_trait]
impl CoordinationSettings for CaseSettings {
    fn decode(&self, bytes: &[u8]) -> Result<JsonValue, SettingsDecodeError> {
        match serde_json::from_slice::<JsonValue>(bytes) {
            Ok(JsonValue::Object(mut fields)) => match fields.remove("settings") {
                Some(settings @ JsonValue::Object(_)) => Ok(settings),
                Some(_not_object) => Err(SettingsDecodeError::SettingsNotAnObject),
                None => Err(SettingsDecodeError::MissingSettings),
            },
            Ok(
                JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::String(_)
                | JsonValue::Array(_),
            ) => Err(SettingsDecodeError::NotAnObject),
            Err(_invalid) => Err(SettingsDecodeError::InvalidJson),
        }
    }

    async fn current(&self) -> Result<Option<JsonValue>, SettingsFailure> {
        Ok(self.current.clone())
    }

    fn merge_over_saved(&self, incoming: &JsonValue, saved: Option<&JsonValue>) -> JsonValue {
        let saved_members = saved.and_then(JsonValue::as_object);
        let Some(incoming_members) = incoming.as_object() else {
            return JsonValue::Object(BTreeMap::new().into_iter().collect());
        };
        let mut merged = BTreeMap::new();
        for (key, value) in incoming_members {
            let chosen = match saved_members.and_then(|members| members.get(key)) {
                Some(saved_value) if value.as_str() == Some(REDACTED) => saved_value.clone(),
                Some(_present) | None => value.clone(),
            };
            merged.insert(key.clone(), chosen);
        }
        JsonValue::Object(merged.into_iter().collect())
    }

    async fn validated_params(
        &self,
        settings: &JsonValue,
    ) -> Result<CoordinationRedisParams, ValidationFailure> {
        let params = CoordinationRedisParams::from_value(settings)
            .map_err(|error| ValidationFailure::Resolution(error.to_string()))?;
        if !params.has_connection_target() {
            return Err(ValidationFailure::MissingTarget);
        }
        Ok(params)
    }

    fn values(&self, settings: Option<&JsonValue>) -> JsonValue {
        projected(settings, redact_value)
    }

    fn fields(&self, _settings: Option<&JsonValue>) -> Vec<JsonValue> {
        Vec::new()
    }

    fn mask(&self, settings: Option<&JsonValue>) -> JsonValue {
        projected(settings, |_key, _value| {
            JsonValue::String(REDACTED.to_owned())
        })
    }

    fn scrub(&self, message: &str, settings: &JsonValue) -> String {
        let mut scrubbed = message.to_owned();
        let Some(members) = settings.as_object() else {
            return scrubbed;
        };
        for (key, value) in members {
            if !matches!(key.as_str(), "password" | "sentinel_password" | "url") {
                continue;
            }
            let Some(secret) = value.as_str().filter(|text| !text.is_empty()) else {
                continue;
            };
            scrubbed = scrubbed.replace(secret, REDACTED);
        }
        scrubbed
    }

    fn source(
        &self,
        settings: Option<&JsonValue>,
        cache_is_redis: bool,
        environment: &BTreeMap<String, String>,
    ) -> Option<&'static str> {
        if settings
            .and_then(JsonValue::as_object)
            .is_some_and(|members| !members.is_empty())
        {
            return Some("coordination_redis");
        }
        if cache_is_redis {
            return Some("cache_backend");
        }
        if environment.contains_key("REDIS_HOST") || environment.contains_key("REDIS_URL") {
            return Some("environment");
        }
        None
    }
}

pub(super) struct CaseDatabase {
    row: Mutex<Option<Value>>,
    writes: Mutex<Vec<Value>>,
}

impl CaseDatabase {
    pub(super) fn new(row: Option<Value>) -> Self {
        Self {
            row: Mutex::new(row),
            writes: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn last_write(&self) -> Value {
        let writes = self.writes.lock().unwrap_or_else(PoisonError::into_inner);
        match writes.last() {
            Some(row) => row.clone(),
            None => Value::Null,
        }
    }
}

#[async_trait]
impl GeneralSettingsRows for CaseDatabase {
    async fn read(&self) -> Result<Option<JsonValue>, SettingsFailure> {
        Ok(self
            .row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    async fn write(&self, row: &JsonValue) -> Result<(), SettingsFailure> {
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(row.clone());
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = Some(row.clone());
        Ok(())
    }
}

pub(super) struct CountInvalidation {
    pub(super) calls: AtomicUsize,
}

#[async_trait]
impl GeneralSettingsInvalidation for CountInvalidation {
    async fn invalidate(&self) -> Result<(), SettingsFailure> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct ProbeCounters {
    pub(super) built: AtomicUsize,
    pub(super) pinged: AtomicUsize,
    pub(super) disconnected: AtomicUsize,
}

pub(super) struct CaseProbe {
    plan: Probe,
    message: String,
    pub(super) counters: Arc<ProbeCounters>,
}

struct CaseRedis {
    plan: Probe,
    message: String,
    counters: Arc<ProbeCounters>,
}

#[async_trait]
impl DisposableRedisFactory for CaseProbe {
    async fn build(
        &self,
        _params: &CoordinationRedisParams,
    ) -> Result<Arc<dyn DisposableRedis>, ProbeFailure> {
        self.counters.built.fetch_add(1, Ordering::Relaxed);
        match self.plan {
            Probe::BuildError => Err(ProbeFailure {
                message: self.message.clone(),
            }),
            Probe::Healthy | Probe::Error => Ok(Arc::new(CaseRedis {
                plan: self.plan,
                message: self.message.clone(),
                counters: Arc::clone(&self.counters),
            })),
        }
    }
}

#[async_trait]
impl DisposableRedis for CaseRedis {
    async fn ping(&self) -> Result<(), ProbeFailure> {
        self.counters.pinged.fetch_add(1, Ordering::Relaxed);
        match self.plan {
            Probe::Error => Err(ProbeFailure {
                message: self.message.clone(),
            }),
            Probe::Healthy | Probe::BuildError => Ok(()),
        }
    }

    async fn disconnect(&self) -> Result<(), ProbeFailure> {
        self.counters.disconnected.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

pub(super) struct RecordingAudit {
    enabled: bool,
    pub(super) entries: Mutex<Vec<CoordinationRedisAuditEntry>>,
}

impl CoordinationRedisAudit for RecordingAudit {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn submit(&self, entry: CoordinationRedisAuditEntry) -> AuditAdmission {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
        AuditAdmission::Accepted
    }
}

pub(super) fn audit_rows(entries: &[CoordinationRedisAuditEntry]) -> Value {
    let mut rows = Vec::with_capacity(entries.len());
    for entry in entries {
        rows.push(audit_row(entry));
    }
    Value::Array(rows)
}

fn audit_row(entry: &CoordinationRedisAuditEntry) -> Value {
    let header = entry
        .litellm_changed_by
        .as_ref()
        .filter(|value| !value.is_empty());
    let user = entry.user_id.as_ref().filter(|value| !value.is_empty());
    let changed_by = match header.or(user) {
        Some(value) => value.clone(),
        None => LITELLM_PROXY_ADMIN_NAME.to_owned(),
    };
    let api_key = entry
        .api_key
        .as_ref()
        .map(|key| key.expose_secret().to_owned());
    json!({
        "action": entry.action.as_str(),
        "changed_by": changed_by,
        "changed_by_api_key": api_key,
        "table_name": AuditTable::Config.as_str(),
        "object_id": COORDINATION_REDIS_OBJECT_ID,
        "updated_values": parsed_text(&entry.updated_values),
        "before_value": parsed_text(&entry.before_value),
    })
}

fn parsed_text(text: &str) -> Value {
    serde_json::from_str::<Value>(text).unwrap_or(Value::Null)
}
