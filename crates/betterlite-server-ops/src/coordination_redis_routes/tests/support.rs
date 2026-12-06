use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_identity::roles::Role;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::audit_events::enums::AuditAction;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use serde_json::json;
use tower::ServiceExt as _;

use crate::coordination_redis_routes::audit::{
    AuditAdmission, CoordinationRedisAudit, CoordinationRedisAuditEntry,
};
use crate::coordination_redis_routes::database::GeneralSettingsRows;
use crate::coordination_redis_routes::invalidation::GeneralSettingsInvalidation;
use crate::coordination_redis_routes::probe::{
    DisposableRedis, DisposableRedisFactory, ProbeFailure,
};
use crate::coordination_redis_routes::route::router;
use crate::coordination_redis_routes::settings::{
    CoordinationSettings, SettingsDecodeError, SettingsFailure, ValidationFailure,
};
use crate::coordination_redis_routes::state::CoordinationRedisRoutesState;

pub const REDACTED: &str = "***REDACTED***";

pub fn empty_object() -> JsonValue {
    JsonValue::Object(BTreeMap::<String, JsonValue>::new().into_iter().collect())
}

pub fn timeline() -> Arc<Mutex<Vec<&'static str>>> {
    Arc::new(Mutex::new(Vec::new()))
}

pub fn record(timeline: &Mutex<Vec<&'static str>>, event: &'static str) {
    timeline
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(event);
}

pub fn events(timeline: &Mutex<Vec<&'static str>>) -> Vec<&'static str> {
    timeline
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

#[derive(Clone)]
pub enum ValidationPlan {
    Accept,
    MissingTarget,
    InvalidFields(String),
    Resolution(String),
}

pub struct FakeSettings {
    pub current: Result<Option<JsonValue>, SettingsFailure>,
    pub validation: ValidationPlan,
}

impl Default for FakeSettings {
    fn default() -> Self {
        Self {
            current: Ok(None),
            validation: ValidationPlan::Accept,
        }
    }
}

// The route's half of B1652 for the tests: the same merge, redaction, masking and scrub rules.
#[async_trait]
impl CoordinationSettings for FakeSettings {
    fn decode(&self, bytes: &[u8]) -> Result<JsonValue, SettingsDecodeError> {
        match serde_json::from_slice::<JsonValue>(bytes) {
            Ok(JsonValue::Object(mut fields)) => match fields.remove("settings") {
                Some(settings @ JsonValue::Object(_)) => Ok(settings),
                Some(_) => Err(SettingsDecodeError::SettingsNotAnObject),
                None => Err(SettingsDecodeError::MissingSettings),
            },
            Ok(
                JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::String(_)
                | JsonValue::Array(_),
            ) => Err(SettingsDecodeError::NotAnObject),
            Err(_) => Err(SettingsDecodeError::InvalidJson),
        }
    }

    async fn current(&self) -> Result<Option<JsonValue>, SettingsFailure> {
        self.current.clone()
    }

    fn merge_over_saved(&self, incoming: &JsonValue, saved: Option<&JsonValue>) -> JsonValue {
        let saved_members = saved.and_then(JsonValue::as_object);
        let Some(incoming_members) = incoming.as_object() else {
            return empty_object();
        };
        let merged = incoming_members
            .iter()
            .map(|(key, value)| {
                let chosen = match saved_members.and_then(|members| members.get(key)) {
                    Some(saved_value) if value.as_str() == Some(REDACTED) => saved_value.clone(),
                    Some(_) | None => value.clone(),
                };
                (key.clone(), chosen)
            })
            .collect();
        JsonValue::Object(merged)
    }

    async fn validated_params(
        &self,
        settings: &JsonValue,
    ) -> Result<CoordinationRedisParams, ValidationFailure> {
        match &self.validation {
            ValidationPlan::Accept => CoordinationRedisParams::from_value(settings)
                .map_err(|error| ValidationFailure::Resolution(error.to_string())),
            ValidationPlan::MissingTarget => Err(ValidationFailure::MissingTarget),
            ValidationPlan::InvalidFields(fields) => {
                Err(ValidationFailure::InvalidFields(fields.clone()))
            }
            ValidationPlan::Resolution(message) => {
                Err(ValidationFailure::Resolution(message.clone()))
            }
        }
    }

    fn values(&self, settings: Option<&JsonValue>) -> JsonValue {
        redacted_object(settings, masked_value)
    }

    fn fields(&self, settings: Option<&JsonValue>) -> Vec<JsonValue> {
        let members = settings.and_then(JsonValue::as_object);
        let mut catalog = Vec::with_capacity(FIELD_NAMES.len());
        for name in FIELD_NAMES {
            let value = members
                .and_then(|members| members.get(name))
                .map_or(JsonValue::Null, |value| masked_value(name, value));
            catalog.push(json!({
                "field_name": name,
                "field_type": "String",
                "field_value": value,
                "field_description": "test field",
                "field_default": null,
                "ui_field_name": name,
                "section": "connection",
            }));
        }
        catalog
    }

    fn mask(&self, settings: Option<&JsonValue>) -> JsonValue {
        redacted_object(settings, mask_every_value)
    }

    fn scrub(&self, message: &str, settings: &JsonValue) -> String {
        let mut scrubbed = message.to_owned();
        let Some(members) = settings.as_object() else {
            return scrubbed;
        };
        for (key, value) in members {
            let Some(secret) = value.as_str().filter(|_text| credential(key)) else {
                continue;
            };
            if secret.is_empty() {
                continue;
            }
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

const FIELD_NAMES: [&str; 4] = ["host", "port", "password", "url"];

fn credential(key: &str) -> bool {
    matches!(key, "password" | "sentinel_password" | "url")
}

fn masked_value(key: &str, value: &JsonValue) -> JsonValue {
    if credential(key) && !value.is_null() {
        JsonValue::String(REDACTED.to_owned())
    } else {
        value.clone()
    }
}

fn mask_every_value(_key: &str, _value: &JsonValue) -> JsonValue {
    JsonValue::String(REDACTED.to_owned())
}

fn redacted_object(
    settings: Option<&JsonValue>,
    project: fn(&str, &JsonValue) -> JsonValue,
) -> JsonValue {
    let Some(members) = settings.and_then(JsonValue::as_object) else {
        return empty_object();
    };
    let projected = members
        .iter()
        .map(|(key, value)| (key.clone(), project(key, value)))
        .collect();
    JsonValue::Object(projected)
}

#[derive(Default)]
pub struct FakeDatabase {
    pub row: Mutex<Option<JsonValue>>,
    pub writes: Mutex<Vec<JsonValue>>,
    pub fail_read: bool,
    pub fail_write: bool,
    pub timeline: Arc<Mutex<Vec<&'static str>>>,
}

impl FakeDatabase {
    pub fn holding(row: JsonValue) -> Self {
        Self {
            row: Mutex::new(Some(row)),
            writes: Mutex::new(Vec::new()),
            fail_read: false,
            fail_write: false,
            timeline: timeline(),
        }
    }

    pub fn written(&self) -> Vec<JsonValue> {
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl GeneralSettingsRows for FakeDatabase {
    async fn read(&self) -> Result<Option<JsonValue>, SettingsFailure> {
        record(&self.timeline, "read");
        if self.fail_read {
            Err(SettingsFailure::Database("the read failed".to_owned()))
        } else {
            Ok(self
                .row
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone())
        }
    }

    async fn write(&self, row: &JsonValue) -> Result<(), SettingsFailure> {
        record(&self.timeline, "write");
        if self.fail_write {
            return Err(SettingsFailure::Database("the write failed".to_owned()));
        }
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(row.clone());
        Ok(())
    }
}

pub struct FakeInvalidation {
    pub fail: bool,
    pub calls: Mutex<u32>,
    pub timeline: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl GeneralSettingsInvalidation for FakeInvalidation {
    async fn invalidate(&self) -> Result<(), SettingsFailure> {
        record(&self.timeline, "invalidate");
        {
            let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
            *calls = calls.saturating_add(1);
        }
        if self.fail {
            return Err(SettingsFailure::Database(
                "the invalidation failed".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub enum ProbePlan {
    Healthy,
    BuildError(String),
    PingError(String),
    Slow,
}

pub struct FakeProbe {
    pub plan: ProbePlan,
    pub builds: Arc<Mutex<u32>>,
    pub built: Mutex<Vec<CoordinationRedisParams>>,
    pub disconnects: Arc<Mutex<u32>>,
}

struct FakeRedis {
    plan: ProbePlan,
    disconnects: Arc<Mutex<u32>>,
}

#[async_trait]
impl DisposableRedisFactory for FakeProbe {
    async fn build(
        &self,
        params: &CoordinationRedisParams,
    ) -> Result<Arc<dyn DisposableRedis>, ProbeFailure> {
        {
            let mut count = self.builds.lock().unwrap_or_else(PoisonError::into_inner);
            *count = count.saturating_add(1);
        }
        self.built
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(params.clone());
        if let ProbePlan::BuildError(message) = &self.plan {
            return Err(ProbeFailure {
                message: message.clone(),
            });
        }
        Ok(Arc::new(FakeRedis {
            plan: self.plan.clone(),
            disconnects: Arc::clone(&self.disconnects),
        }))
    }
}

#[async_trait]
impl DisposableRedis for FakeRedis {
    async fn ping(&self) -> Result<(), ProbeFailure> {
        match &self.plan {
            ProbePlan::Healthy | ProbePlan::BuildError(_) => Ok(()),
            ProbePlan::PingError(message) => Err(ProbeFailure {
                message: message.clone(),
            }),
            ProbePlan::Slow => {
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok(())
            }
        }
    }

    async fn disconnect(&self) -> Result<(), ProbeFailure> {
        {
            let mut count = self
                .disconnects
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *count = count.saturating_add(1);
        }
        Ok(())
    }
}

pub struct RecordingAudit {
    pub enabled: bool,
    pub admission: AuditAdmission,
    pub entries: Mutex<Vec<CoordinationRedisAuditEntry>>,
    pub timeline: Arc<Mutex<Vec<&'static str>>>,
}

impl RecordingAudit {
    pub fn enabled(timeline: Arc<Mutex<Vec<&'static str>>>) -> Self {
        Self {
            enabled: true,
            admission: AuditAdmission::Accepted,
            entries: Mutex::new(Vec::new()),
            timeline,
        }
    }

    pub fn taken(&self) -> Vec<CoordinationRedisAuditEntry> {
        std::mem::take(&mut *self.entries.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl CoordinationRedisAudit for RecordingAudit {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn submit(&self, entry: CoordinationRedisAuditEntry) -> AuditAdmission {
        record(&self.timeline, "audit");
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
        self.admission
    }
}

pub struct Harness {
    pub settings: Arc<FakeSettings>,
    pub database: Option<Arc<FakeDatabase>>,
    pub invalidation: Arc<FakeInvalidation>,
    pub probe: Arc<FakeProbe>,
    pub audit: Arc<RecordingAudit>,
    pub config: Arc<ProxyConfigState>,
    pub cache_is_redis: bool,
    pub environment: Arc<BTreeMap<String, String>>,
    pub timeline: Arc<Mutex<Vec<&'static str>>>,
}

// A bool in the harness parts; the newtype keeps struct_excessive_bools off the four switches
#[derive(Debug, Clone, Copy)]
pub struct HarnessSwitch(pub bool);

pub struct HarnessParts {
    pub settings: FakeSettings,
    pub database: Option<FakeDatabase>,
    pub invalidation_fails: HarnessSwitch,
    pub probe: ProbePlan,
    pub audit_enabled: HarnessSwitch,
    pub audit_admission: AuditAdmission,
    pub store_model_in_db: HarnessSwitch,
    pub cache_is_redis: HarnessSwitch,
    pub environment: BTreeMap<String, String>,
    pub general_settings_yaml: BTreeMap<String, JsonValue>,
}

impl Default for HarnessParts {
    fn default() -> Self {
        Self {
            settings: FakeSettings::default(),
            database: Some(FakeDatabase::default()),
            invalidation_fails: HarnessSwitch(false),
            probe: ProbePlan::Healthy,
            audit_enabled: HarnessSwitch(true),
            audit_admission: AuditAdmission::Accepted,
            store_model_in_db: HarnessSwitch(true),
            cache_is_redis: HarnessSwitch(false),
            environment: BTreeMap::new(),
            general_settings_yaml: BTreeMap::new(),
        }
    }
}

impl Harness {
    pub fn start(parts: HarnessParts) -> Self {
        let timeline = timeline();
        let database = parts.database.map(|mut database| {
            database.timeline = Arc::clone(&timeline);
            Arc::new(database)
        });
        let invalidation = Arc::new(FakeInvalidation {
            fail: parts.invalidation_fails.0,
            calls: Mutex::new(0),
            timeline: Arc::clone(&timeline),
        });
        let probe = Arc::new(FakeProbe {
            plan: parts.probe,
            builds: Arc::new(Mutex::new(0)),
            built: Mutex::new(Vec::new()),
            disconnects: Arc::new(Mutex::new(0)),
        });
        let audit = Arc::new(RecordingAudit {
            enabled: parts.audit_enabled.0,
            admission: parts.audit_admission,
            entries: Mutex::new(Vec::new()),
            timeline: Arc::clone(&timeline),
        });
        let mut config =
            ProxyConfigState::new(PathBuf::from("/config.yaml"), parts.store_model_in_db.0);
        config
            .general_settings
            .load_yaml(parts.general_settings_yaml);
        let config = Arc::new(config);
        Self {
            settings: Arc::new(parts.settings),
            database,
            invalidation,
            probe,
            audit,
            config,
            cache_is_redis: parts.cache_is_redis.0,
            environment: Arc::new(parts.environment),
            timeline,
        }
    }

    pub fn built_params(&self) -> Vec<CoordinationRedisParams> {
        self.probe
            .built
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn probe_builds(&self) -> u32 {
        *self
            .probe
            .builds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn probe_disconnects(&self) -> u32 {
        *self
            .probe
            .disconnects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn state(&self) -> CoordinationRedisRoutesState {
        let settings: Arc<dyn CoordinationSettings> = Arc::<FakeSettings>::clone(&self.settings);
        let invalidation: Arc<dyn GeneralSettingsInvalidation> =
            Arc::<FakeInvalidation>::clone(&self.invalidation);
        let probe: Arc<dyn DisposableRedisFactory> = Arc::<FakeProbe>::clone(&self.probe);
        let audit: Arc<dyn CoordinationRedisAudit> = Arc::<RecordingAudit>::clone(&self.audit);
        let database = self
            .database
            .as_ref()
            .map(|database| -> Arc<dyn GeneralSettingsRows> {
                Arc::<FakeDatabase>::clone(database)
            });
        CoordinationRedisRoutesState {
            settings,
            database,
            invalidation,
            probe,
            audit,
            config: Arc::clone(&self.config),
            cache_is_redis: self.cache_is_redis,
            environment: Arc::clone(&self.environment),
        }
    }
}

pub fn principal(role: Role) -> AuthContext {
    let value = json!({
        "principal_type": "human",
        "subject": "caller",
        "auth_method": "api_key",
        "roles": [role],
    });
    AuthContext {
        principal: serde_json::from_value(value).unwrap(),
    }
}

// A proxy_admin principal whose key carries the user_id and api_key user_api_key_dict does.
pub fn keyed_principal(user_id: &str) -> AuthContext {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String(user_id.to_owned()));
    fields.insert(
        "user_role".to_owned(),
        JsonData::String("proxy_admin".to_owned()),
    );
    fields.insert(
        "api_key".to_owned(),
        JsonData::String("sk-hashed-value".to_owned()),
    );
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let value = json!({
        "principal_type": "human",
        "subject": "caller",
        "auth_method": "api_key",
        "roles": [Role::PlatformAdmin],
    });
    let mut principal: Principal = serde_json::from_value(value).unwrap();
    principal.source_key = SourceKey(Some(key));
    AuthContext { principal }
}

pub fn admin() -> AuthContext {
    principal(Role::PlatformAdmin)
}

pub fn viewer() -> AuthContext {
    principal(Role::PlatformViewer)
}

pub const SETTINGS_PATH: &str = "/coordination_redis/settings";

pub const TEST_PATH: &str = "/coordination_redis/settings/test";

#[cfg(test)]
pub async fn get(harness: &Harness, caller: AuthContext) -> (StatusCode, JsonValue) {
    call(
        harness,
        request(Method::GET, SETTINGS_PATH, Some(caller), Vec::new(), &[]),
    )
    .await
}

#[cfg(test)]
pub async fn post(
    harness: &Harness,
    caller: AuthContext,
    body: Option<&JsonValue>,
    headers: &[(&str, &str)],
) -> (StatusCode, JsonValue) {
    call(
        harness,
        request(
            Method::POST,
            SETTINGS_PATH,
            Some(caller),
            body_bytes(body),
            headers,
        ),
    )
    .await
}

#[cfg(test)]
pub async fn post_raw(
    harness: &Harness,
    caller: AuthContext,
    body: Vec<u8>,
) -> (StatusCode, JsonValue) {
    call(
        harness,
        request(Method::POST, SETTINGS_PATH, Some(caller), body, &[]),
    )
    .await
}

#[cfg(test)]
pub async fn test(
    harness: &Harness,
    caller: AuthContext,
    body: Option<&JsonValue>,
) -> (StatusCode, JsonValue) {
    call(
        harness,
        request(Method::POST, TEST_PATH, Some(caller), body_bytes(body), &[]),
    )
    .await
}

fn body_bytes(body: Option<&JsonValue>) -> Vec<u8> {
    body.map_or_else(Vec::new, |value| serde_json::to_vec(value).unwrap())
}

pub fn request(
    method: Method,
    path: &str,
    caller: Option<AuthContext>,
    body: Vec<u8>,
    headers: &[(&str, &str)],
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut built = builder.body(Body::from(body)).unwrap();
    if let Some(caller) = caller {
        let _previous = built.extensions_mut().insert(caller);
    }
    built
}

pub async fn answer(response: axum::response::Response) -> (StatusCode, JsonValue) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(JsonValue::Null);
    (status, body)
}

async fn call(harness: &Harness, prepared: Request<Body>) -> (StatusCode, JsonValue) {
    let response = router(harness.state()).oneshot(prepared).await.unwrap();
    answer(response).await
}

// No AuthContext extension stands for a request no middleware authenticated.
#[cfg(test)]
pub async fn send_anonymous(
    harness: &Harness,
    method: Method,
    path: &str,
    body: Option<&JsonValue>,
) -> (StatusCode, JsonValue) {
    call(harness, request(method, path, None, body_bytes(body), &[])).await
}

pub fn save_body(settings: JsonValue) -> JsonValue {
    json!({ "settings": settings })
}

pub fn audit_entry(entries: &[CoordinationRedisAuditEntry]) -> &CoordinationRedisAuditEntry {
    entries.first().unwrap()
}

pub fn action_updated(entry: &CoordinationRedisAuditEntry) -> bool {
    entry.action == AuditAction::Updated
}
