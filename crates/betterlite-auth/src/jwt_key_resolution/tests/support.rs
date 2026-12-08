use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_settings::groups::VirtualKeyFields;
use betterlite_config::sections::jwt_settings::records::{
    IssuerConfig, UnregisteredClientBehavior,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_paths::paths::Document;
use secrecy::{ExposeSecret as _, SecretString};
use tracing::Subscriber;
use tracing::field::{Field, Visit};
use tracing::subscriber::{self, DefaultGuard};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_lookup::jwt::{JwtError, JwtMappingSource};
use crate::auth_read::jwt_rows::{JwtMappingFilter, JwtMappingRow};
use crate::master_database_auth::ports::MasterKeyResolver;
use crate::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

use super::super::pending::PendingAutoRegister;
use super::super::ports::{
    AutoRegisterDependencies, KeyCreator, LookupDependencies, MappingCache, MappingWrite,
    MappingWriteError, NewKey, NewMapping,
};

pub(super) type Events = Arc<Mutex<Vec<String>>>;

pub(super) fn lookup_deps<'deps>(
    settings: &'deps Settings,
    source: Option<&'deps dyn JwtMappingSource>,
    cache: &'deps dyn MappingCache,
    identity: &'deps dyn MasterKeyResolver,
) -> LookupDependencies<'deps> {
    LookupDependencies {
        settings,
        source,
        cache,
        identity,
    }
}

pub(super) fn registration_deps<'deps>(
    settings: &'deps Settings,
    source: Option<&'deps dyn JwtMappingSource>,
    cache: &'deps dyn MappingCache,
    identity: &'deps dyn MasterKeyResolver,
    keys: &'deps dyn KeyCreator,
    mappings: &'deps dyn MappingWrite,
) -> AutoRegisterDependencies<'deps> {
    AutoRegisterDependencies {
        settings,
        source,
        cache,
        identity,
        keys,
        mappings,
    }
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

pub(super) fn events() -> Events {
    Arc::new(Mutex::new(Vec::new()))
}

pub(super) fn recorded(events: &Events) -> Vec<String> {
    lock(events).clone()
}

pub(super) fn document(text: &str) -> Document {
    Document {
        json: serde_json::from_str(text).unwrap(),
    }
}

pub(super) fn settings(
    behavior: UnregisteredClientBehavior,
    claim_field: Option<&str>,
) -> Settings {
    let mut settings = Settings::default();
    settings.virtual_keys = VirtualKeyFields {
        virtual_key_claim_field: claim_field.map(str::to_owned),
        virtual_key_mapping_cache_ttl: 300.0_f64,
        unregistered_client: behavior,
    };
    settings
}

pub(super) fn issuer(
    name: &str,
    claim_field: Option<&str>,
    behavior: Option<UnregisteredClientBehavior>,
) -> IssuerConfig {
    IssuerConfig {
        issuer: name.to_owned(),
        jwks_url: None,
        audience: None,
        disable_audience_validation: false,
        user_id_jwt_field: None,
        user_email_jwt_field: None,
        team_id_jwt_field: None,
        team_ids_jwt_field: None,
        org_id_jwt_field: None,
        end_user_id_jwt_field: None,
        virtual_key_claim_field: claim_field.map(str::to_owned),
        unregistered_client: behavior,
    }
}

pub(super) fn key(token_hash: &str, org_id: Option<&str>, end_user_id: Option<&str>) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    fields.insert("token".to_owned(), JsonData::String(token_hash.to_owned()));
    if let Some(org_id) = org_id {
        fields.insert("org_id".to_owned(), JsonData::String(org_id.to_owned()));
    }
    if let Some(end_user_id) = end_user_id {
        fields.insert(
            "end_user_id".to_owned(),
            JsonData::String(end_user_id.to_owned()),
        );
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(super) fn pending() -> PendingAutoRegister {
    PendingAutoRegister {
        claim_field: "role".to_owned(),
        claim_value: "admin".to_owned(),
        cache_key: "jwt_key_mapping:https://idp:role:admin".to_owned(),
        jwt_issuer: Some("https://idp".to_owned()),
    }
}

pub(super) fn cache_failure() -> AuthFailure {
    AuthFailure::Other {
        message: "cache unavailable".to_owned(),
        param: None,
    }
}

pub(super) fn database_failure() -> AuthFailure {
    AuthFailure::Database(DbError {
        error_type: ErrorType::Prisma,
        message: "connection reset".to_owned(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    })
}

pub(super) fn identity_failure() -> AuthFailure {
    AuthFailure::Other {
        message: "Invalid proxy server token passed".to_owned(),
        param: None,
    }
}

pub(super) fn mapping_row(issuer: &str, claim: &str, value: &str, token: &str) -> JwtMappingRow {
    JwtMappingRow {
        token: token.to_owned(),
        jwt_issuer: issuer.to_owned(),
        jwt_claim_name: claim.to_owned(),
        jwt_claim_value: value.to_owned(),
    }
}

pub(super) fn read_failure() -> JwtError {
    JwtError::Lookup(DbLookupError::Database(DbError {
        error_type: ErrorType::Prisma,
        message: "connection reset".to_owned(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }))
}

pub(super) struct TestCache {
    pub(super) events: Events,
    values: Mutex<BTreeMap<String, String>>,
    pub(super) fail_set: bool,
    pub(super) fail_delete: bool,
}

impl TestCache {
    pub(super) fn new(events: &Events) -> Self {
        Self {
            events: Arc::clone(events),
            values: Mutex::new(BTreeMap::new()),
            fail_set: false,
            fail_delete: false,
        }
    }

    pub(super) fn with_set_failure(events: &Events) -> Self {
        Self {
            fail_set: true,
            ..Self::new(events)
        }
    }

    pub(super) fn with_delete_failure(events: &Events) -> Self {
        Self {
            fail_delete: true,
            ..Self::new(events)
        }
    }

    pub(super) fn seed(&self, key: &str, value: &str) {
        lock(&self.values).insert(key.to_owned(), value.to_owned());
    }
}

#[async_trait]
impl MappingCache for TestCache {
    async fn get(&self, key: &str) -> Option<String> {
        lock(&self.events).push(format!("cache get {key}"));
        lock(&self.values).get(key).cloned()
    }

    async fn set(&self, key: &str, value: &str, ttl: f64) -> Result<(), AuthFailure> {
        lock(&self.events).push(format!("cache set {key} {value} ttl {ttl}"));
        if self.fail_set {
            return Err(cache_failure());
        }
        lock(&self.values).insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<(), AuthFailure> {
        lock(&self.events).push(format!("cache delete {key}"));
        if self.fail_delete {
            return Err(cache_failure());
        }
        lock(&self.values).remove(key);
        Ok(())
    }
}

pub(super) struct FilteringSource {
    pub(super) events: Events,
    rows: Vec<(JwtMappingRow, bool)>,
}

impl FilteringSource {
    pub(super) fn new(events: &Events, rows: Vec<(JwtMappingRow, bool)>) -> Self {
        Self {
            events: Arc::clone(events),
            rows,
        }
    }
}

#[async_trait]
impl JwtMappingSource for FilteringSource {
    async fn find_active_mapping(
        &self,
        filter: &JwtMappingFilter,
    ) -> Result<Option<JwtMappingRow>, JwtError> {
        lock(&self.events).push(format!(
            "mapping find {} {} issuer={} active={}",
            filter.claim_name, filter.claim_value, filter.issuer, filter.active
        ));
        Ok(self
            .rows
            .iter()
            .find(|(row, active)| {
                *active == filter.active
                    && row.jwt_issuer == filter.issuer
                    && row.jwt_claim_name == filter.claim_name
                    && row.jwt_claim_value == filter.claim_value
            })
            .map(|(row, _)| row.clone()))
    }

    async fn mappings_for_tokens(
        &self,
        _hashed_tokens: &[String],
    ) -> Result<Vec<JwtMappingRow>, JwtError> {
        Ok(Vec::new())
    }
}

pub(super) struct ScriptedSource {
    pub(super) events: Events,
    responses: Mutex<VecDeque<Option<String>>>,
}

impl ScriptedSource {
    pub(super) fn new(events: &Events, responses: Vec<Option<&str>>) -> Self {
        Self {
            events: Arc::clone(events),
            responses: Mutex::new(
                responses
                    .into_iter()
                    .map(|response| response.map(str::to_owned))
                    .collect(),
            ),
        }
    }
}

#[async_trait]
impl JwtMappingSource for ScriptedSource {
    async fn find_active_mapping(
        &self,
        filter: &JwtMappingFilter,
    ) -> Result<Option<JwtMappingRow>, JwtError> {
        lock(&self.events).push(format!(
            "mapping find {} {} issuer={} active={}",
            filter.claim_name, filter.claim_value, filter.issuer, filter.active
        ));
        let response = lock(&self.responses).pop_front().flatten();
        Ok(response.map(|token| {
            mapping_row(
                &filter.issuer,
                &filter.claim_name,
                &filter.claim_value,
                &token,
            )
        }))
    }

    async fn mappings_for_tokens(
        &self,
        _hashed_tokens: &[String],
    ) -> Result<Vec<JwtMappingRow>, JwtError> {
        Ok(Vec::new())
    }
}

pub(super) struct FailingSource {
    pub(super) events: Events,
}

#[async_trait]
impl JwtMappingSource for FailingSource {
    async fn find_active_mapping(
        &self,
        filter: &JwtMappingFilter,
    ) -> Result<Option<JwtMappingRow>, JwtError> {
        lock(&self.events).push(format!(
            "mapping find {} {} issuer={} active={}",
            filter.claim_name, filter.claim_value, filter.issuer, filter.active
        ));
        Err(read_failure())
    }

    async fn mappings_for_tokens(
        &self,
        _hashed_tokens: &[String],
    ) -> Result<Vec<JwtMappingRow>, JwtError> {
        Ok(Vec::new())
    }
}

pub(super) struct TestIdentity {
    pub(super) events: Events,
    keys: Mutex<BTreeMap<String, UserAPIKeyAuth>>,
    pub(super) failure: Option<AuthFailure>,
}

impl TestIdentity {
    pub(super) fn new(events: &Events) -> Self {
        Self {
            events: Arc::clone(events),
            keys: Mutex::new(BTreeMap::new()),
            failure: None,
        }
    }

    pub(super) fn with_key(events: &Events, token_hash: &str, key: UserAPIKeyAuth) -> Self {
        let identity = Self::new(events);
        lock(&identity.keys).insert(token_hash.to_owned(), key);
        identity
    }

    pub(super) fn failing(events: &Events) -> Self {
        Self {
            failure: Some(identity_failure()),
            ..Self::new(events)
        }
    }
}

#[async_trait]
impl MasterKeyResolver for TestIdentity {
    async fn resolve(&self, hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        lock(&self.events).push(format!("identity resolve {hashed_token}"));
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        match lock(&self.keys).get(hashed_token).cloned() {
            Some(key) => Ok(key),
            None => Err(identity_failure()),
        }
    }
}

pub(super) struct TestKeyCreator {
    pub(super) events: Events,
    pub(super) plaintext: String,
    pub(super) failure: Option<AuthFailure>,
}

pub(super) fn key_creator(events: &Events, plaintext: &str) -> TestKeyCreator {
    TestKeyCreator {
        events: Arc::clone(events),
        plaintext: plaintext.to_owned(),
        failure: None,
    }
}

#[async_trait]
impl KeyCreator for TestKeyCreator {
    async fn create(&self, request: NewKey<'_>) -> Result<SecretString, AuthFailure> {
        lock(&self.events).push(format!(
            "key create team={} user={} org={} agent={} metadata auto_registered=true jwt_claim_field={} jwt_claim_value={}",
            option(request.team_id),
            option(request.user_id),
            option(request.organization_id),
            option(request.agent_id),
            request.metadata_claim_field,
            request.metadata_claim_value
        ));
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        Ok(SecretString::from(self.plaintext.clone()))
    }
}

pub(super) struct TestMappingWrite {
    pub(super) events: Events,
    pub(super) create_error: Option<MappingWriteError>,
    pub(super) delete_error: Option<MappingWriteError>,
}

impl TestMappingWrite {
    pub(super) fn new(events: &Events) -> Self {
        Self {
            events: Arc::clone(events),
            create_error: None,
            delete_error: None,
        }
    }

    pub(super) fn failing_create(events: &Events, message: &str) -> Self {
        Self {
            create_error: Some(MappingWriteError::message(message.to_owned())),
            ..Self::new(events)
        }
    }

    pub(super) fn unique_conflict(events: &Events) -> Self {
        Self::failing_create(
            events,
            "Unique constraint failed on the fields: (`jwt_issuer`,`jwt_claim_name`,`jwt_claim_value`)",
        )
    }

    pub(super) fn with_delete_failure(events: &Events) -> Self {
        Self {
            delete_error: Some(MappingWriteError::message("delete refused".to_owned())),
            ..Self::new(events)
        }
    }
}

#[async_trait]
impl MappingWrite for TestMappingWrite {
    async fn create(&self, mapping: NewMapping<'_>) -> Result<(), MappingWriteError> {
        lock(&self.events).push(format!(
            "mapping create issuer={} claim={} value={} token={} created_by={} updated_by={}",
            mapping.jwt_issuer,
            mapping.jwt_claim_name,
            mapping.jwt_claim_value,
            mapping.token,
            mapping.created_by,
            mapping.updated_by
        ));
        match &self.create_error {
            Some(error) => Err(MappingWriteError {
                message: error.message.clone(),
                database: error.database.clone(),
            }),
            None => Ok(()),
        }
    }

    async fn delete_key(&self, token_hash: &str) -> Result<(), MappingWriteError> {
        lock(&self.events).push(format!("orphan delete {token_hash}"));
        match &self.delete_error {
            Some(error) => Err(MappingWriteError {
                message: error.message.clone(),
                database: error.database.clone(),
            }),
            None => Ok(()),
        }
    }
}

pub(super) fn option(value: Option<&str>) -> &str {
    match value {
        Some(text) => text,
        None => "none",
    }
}

pub(super) fn exposed(secret: Option<&SecretString>) -> String {
    match secret {
        Some(secret) => secret.expose_secret().to_owned(),
        None => "none".to_owned(),
    }
}

pub(super) struct CapturedLogs {
    pub(super) lines: Arc<Mutex<Vec<String>>>,
}

impl CapturedLogs {
    pub(super) fn take(&self) -> Vec<String> {
        mem::take(&mut *lock(&self.lines))
    }

    pub(super) fn warnings(&self) -> Vec<String> {
        lock(&self.lines)
            .iter()
            .filter(|line| line.starts_with("WARN"))
            .cloned()
            .collect()
    }
}

#[derive(Default)]
struct MessageText {
    text: Option<String>,
}

impl Visit for MessageText {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.text = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.text = Some(format!("{value:?}"));
        }
    }
}

struct CaptureLayer {
    logs: CapturedLogs,
}

impl<S: Subscriber> Layer<S> for CaptureLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut message = MessageText::default();
        event.record(&mut message);
        let metadata = event.metadata();
        let line = format!(
            "{} {} {}",
            metadata.level(),
            metadata.target(),
            message.text.unwrap_or_default()
        );
        lock(&self.logs.lines).push(line);
    }
}

// captures DEBUG through ERROR for the calling thread, which is the thread a current_thread runtime runs on
pub(super) fn capture_logs() -> (CapturedLogs, DefaultGuard) {
    let logs = CapturedLogs {
        lines: Arc::new(Mutex::new(Vec::new())),
    };
    let subscriber = registry().with(CaptureLayer { logs: logs.clone() });
    let guard = subscriber::set_default(subscriber);
    (logs, guard)
}
