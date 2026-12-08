#![allow(clippy::too_many_lines, reason = "test doubles stay in one place")]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_faults::ErrorType;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_prometheus::collector_factory::collector::{Collector, MetricUpdate, MetricValue};
use betterlite_secrets::callback_vars::{Transform, transform_callback_vars};
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredCipher};
use betterlite_server_base::key_fields::values::Amount;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::Serialize;
use tempfile::NamedTempFile;
use tracing::subscriber::{DefaultGuard, set_default};

use crate::bulk_user_write::contracts::{
    PendingUser, PreparedUser, TeamWrite, TeamsData, UserCreateData,
};
use crate::bulk_user_write::error::BulkWriteError;
use crate::bulk_user_write::ports::{
    MemberSpendInvalidation, MetadataFold, MetadataLimits, UserTableActions,
};
use crate::bulk_user_write::user_row::UserRow;
use crate::key_policy_fields::KeyClock;
use crate::proxy_request_contracts::user::{NewUserRequestTeam, TeamUserRole};
use crate::user_contracts::bulk_new::BulkNewUserItem;

// JSON for the tests through serde_json's parser, so no banned object path and no inferred literal type reaches the lint table
macro_rules! json {
    ($($part:tt)*) => {
        serde_json::from_str::<JsonValue>(stringify!($($part)*)).expect("the test JSON")
    };
}
pub(crate) use json;

#[derive(Clone, Default)]
pub(crate) struct EventLog(Arc<Mutex<Vec<String>>>);

impl EventLog {
    pub(crate) fn push(&self, entry: String) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }

    pub(crate) fn events(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

pub(crate) struct Fixture {
    pub(crate) now: DateTime<Utc>,
    pub(crate) reset: BudgetResetSettings,
    pub(crate) database: TimeZoneDatabase,
}

impl Fixture {
    pub(crate) const fn clock(&self) -> KeyClock<'_> {
        KeyClock {
            now: self.now,
            reset: &self.reset,
            database: &self.database,
        }
    }
}

pub(crate) fn fixture() -> Fixture {
    Fixture {
        now: instant("2026-05-01T10:00:00.123456Z"),
        reset: BudgetResetSettings::default(),
        database: TimeZoneDatabase::from_env(),
    }
}

pub(crate) fn instant(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("an RFC 3339 fixture time")
        .with_timezone(&Utc)
}

pub(crate) fn blank(user_id: &str) -> UserRow {
    UserRow {
        user_id: user_id.to_owned(),
        user_email: None,
        user_alias: None,
        user_role: None,
        team_id: None,
        max_budget: None,
        spend: Some(Amount(Decimal::ZERO)),
        models: None,
        metadata: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        budget_duration: None,
        allowed_cache_controls: None,
        sso_user_id: None,
        object_permission_id: None,
        model_max_budget: None,
        model_rpm_limit: None,
        model_tpm_limit: None,
        mcp_rpm_limit: None,
        tag_rpm_limit: None,
        guardrails: None,
        policies: None,
        prompts: None,
        duration: None,
        key_alias: None,
        aliases: None,
        config: None,
        permissions: None,
        blocked: None,
        agent_id: None,
        budget_fallbacks: None,
        budget_limits: None,
        organizations: None,
    }
}

pub(crate) fn row(document: JsonValue) -> UserRow {
    serde_json::from_value(document).expect("the test row is a user row")
}

pub(crate) fn json_data(document: JsonValue) -> JsonData {
    serde_json::from_value(document).expect("the test value is structured data")
}

pub(crate) fn request_team(team_id: &str, role: TeamUserRole) -> NewUserRequestTeam {
    NewUserRequestTeam {
        team_id: team_id.to_owned(),
        max_budget_in_team: None,
        user_role: role,
    }
}

#[derive(Serialize)]
struct BareUserFixture {
    user_id: String,
}

pub(crate) fn prepared(row: UserRow, index: usize, teams: Vec<NewUserRequestTeam>) -> PreparedUser {
    let user_id = row.user_id.clone();
    let document = serde_json::to_value(BareUserFixture {
        user_id: user_id.clone(),
    })
    .expect("a bare row as JSON");
    let request = BulkNewUserItem::from_value(&document).expect("a bare row");
    PreparedUser {
        pending: PendingUser {
            index,
            request,
            user_id,
            teams,
        },
        row,
    }
}

pub(crate) fn member(user_id: &str, role: MemberRole) -> Member {
    member_with(user_id, None, role)
}

pub(crate) fn member_with(user_id: &str, email: Option<&str>, role: MemberRole) -> Member {
    Member {
        base: MemberBase {
            user_id: Some(user_id.to_owned()),
            user_email: email.map(str::to_owned),
        },
        role,
    }
}

#[derive(Serialize)]
struct TeamMemberFixture<'member> {
    user_id: &'member str,
    role: &'member MemberRole,
}

#[derive(Serialize)]
struct TeamFixture<'team> {
    team_id: &'team str,
    members_with_roles: Vec<TeamMemberFixture<'team>>,
}

pub(crate) fn team(team_id: &str, roster: &[(&str, MemberRole)]) -> LiteLLMTeamTable {
    let members: Vec<TeamMemberFixture<'_>> = roster
        .iter()
        .map(|(user_id, role)| TeamMemberFixture { user_id, role })
        .collect();
    let document = serde_json::to_value(TeamFixture {
        team_id,
        members_with_roles: members,
    })
    .expect("the test team as JSON");
    serde_json::from_value(document).expect("the test team is a team row")
}

#[derive(Serialize)]
struct TeamWithFixture {
    team_id: String,
    metadata: JsonValue,
    default_team_member_models: Option<Vec<String>>,
}

pub(crate) fn team_with(
    team_id: &str,
    metadata: JsonValue,
    models: Option<Vec<String>>,
) -> LiteLLMTeamTable {
    let document = serde_json::to_value(TeamWithFixture {
        team_id: team_id.to_owned(),
        metadata,
        default_team_member_models: models,
    })
    .expect("the test team as JSON");
    serde_json::from_value(document).expect("the test team is a team row")
}

pub(crate) fn team_write(
    team_id: &str,
    added: &[&str],
    failed: &[(&str, &str)],
    after: Vec<Member>,
) -> TeamWrite {
    TeamWrite {
        team_id: team_id.to_owned(),
        after,
        added: added.iter().map(|user_id| (*user_id).to_owned()).collect(),
        failed: failed
            .iter()
            .map(|(user_id, reason)| ((*user_id).to_owned(), (*reason).to_owned()))
            .collect(),
    }
}

// a DbError holds a driver error it cannot clone, so a fake failure builds a fresh one per call
pub(crate) const INFRASTRUCTURE_FAILURE: fn() -> BulkWriteError = || BulkWriteError::Database {
    source: DbError::NoDbConnected,
    error_type: ErrorType::Read,
};

pub(crate) const REJECTED_FAILURE: fn() -> BulkWriteError = || BulkWriteError::Database {
    source: DbError::CreateNull,
    error_type: ErrorType::Data,
};

pub(crate) const STORE_FAILURE: fn() -> BulkWriteError = || BulkWriteError::Store {
    source: TeamRecordError::NotAnObject,
};

#[derive(Default)]
pub(crate) struct FakeUsers {
    log: EventLog,
    create_many_failure: Mutex<Option<fn() -> BulkWriteError>>,
    landed: Mutex<BTreeSet<String>>,
    readback_failure: Mutex<Option<fn() -> BulkWriteError>>,
    create_failures: Mutex<BTreeMap<String, fn() -> BulkWriteError>>,
    update_failures: Mutex<BTreeSet<String>>,
    teams: Mutex<BTreeMap<String, Vec<String>>>,
}

impl FakeUsers {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn fail_create_many(&self, failure: fn() -> BulkWriteError) {
        *lock(&self.create_many_failure) = Some(failure);
    }

    pub(crate) fn land(&self, user_ids: &[&str]) {
        let mut landed = lock(&self.landed);
        for user_id in user_ids {
            landed.insert((*user_id).to_owned());
        }
    }

    pub(crate) fn fail_readback(&self, failure: fn() -> BulkWriteError) {
        *lock(&self.readback_failure) = Some(failure);
    }

    pub(crate) fn fail_create(&self, user_id: &str, failure: fn() -> BulkWriteError) {
        lock(&self.create_failures).insert(user_id.to_owned(), failure);
    }

    pub(crate) fn fail_update(&self, user_id: &str) {
        lock(&self.update_failures).insert(user_id.to_owned());
    }

    pub(crate) fn seed_teams(&self, user_id: &str, teams: &[&str]) {
        let stored: Vec<String> = teams.iter().map(|team| (*team).to_owned()).collect();
        lock(&self.teams).insert(user_id.to_owned(), stored);
    }

    pub(crate) fn teams(&self, user_id: &str) -> Vec<String> {
        lock(&self.teams).get(user_id).cloned().unwrap_or_default()
    }

    pub(crate) fn events(&self) -> Vec<String> {
        self.log.events()
    }
}

#[async_trait]
impl UserTableActions for FakeUsers {
    async fn create_many(&self, _payloads: &[UserCreateData]) -> Result<(), BulkWriteError> {
        self.log.push("create_many".to_owned());
        let failure = *lock(&self.create_many_failure);
        let Some(make_failure) = failure else {
            return Ok(());
        };
        Err(make_failure())
    }

    async fn create(&self, payload: &UserCreateData) -> Result<(), BulkWriteError> {
        self.log.push(format!("create:{}", payload.user_id));
        let failure = lock(&self.create_failures).get(&payload.user_id).copied();
        let Some(make_failure) = failure else {
            return Ok(());
        };
        Err(make_failure())
    }

    async fn find_user_ids(&self, user_ids: &[String]) -> Result<BTreeSet<String>, BulkWriteError> {
        self.log.push(format!("find:{}", user_ids.len()));
        let failure = *lock(&self.readback_failure);
        let Some(make_failure) = failure else {
            return Ok(lock(&self.landed).clone());
        };
        Err(make_failure())
    }

    async fn update_teams(&self, user_id: &str, teams: &TeamsData) -> Result<(), BulkWriteError> {
        self.log.push(format!("update:{user_id}"));
        if lock(&self.update_failures).contains(user_id) {
            return Err(STORE_FAILURE());
        }
        lock(&self.teams).insert(user_id.to_owned(), teams.teams.clone());
        Ok(())
    }
}

pub(crate) struct FixedFold {
    pub(crate) log: EventLog,
    pub(crate) output: String,
}

impl MetadataFold for FixedFold {
    fn metadata_json(
        &self,
        metadata: Option<&BTreeMap<String, JsonData>>,
        limits: MetadataLimits<'_>,
    ) -> Result<String, BulkWriteError> {
        let mut marks = Vec::new();
        if let Some(fields) = metadata {
            marks.push(format!("metadata={}", fields.len()));
        }
        if let Some(value) = limits.model_rpm_limit {
            marks.push(format!("model_rpm={}", value.len()));
        }
        if let Some(value) = limits.model_tpm_limit {
            marks.push(format!("model_tpm={}", value.len()));
        }
        if let Some(value) = limits.mcp_rpm_limit {
            marks.push(format!("mcp={}", value.len()));
        }
        if let Some(value) = limits.tag_rpm_limit {
            marks.push(format!("tag={}", value.len()));
        }
        if let Some(value) = limits.guardrails {
            marks.push(format!("guardrails={}", value.len()));
        }
        if let Some(value) = limits.policies {
            marks.push(format!("policies={}", value.len()));
        }
        if let Some(value) = limits.prompts {
            marks.push(format!("prompts={}", value.len()));
        }
        self.log.push(marks.join(","));
        Ok(self.output.clone())
    }
}

pub(crate) struct FailingFold;

impl MetadataFold for FailingFold {
    fn metadata_json(
        &self,
        _metadata: Option<&BTreeMap<String, JsonData>>,
        _limits: MetadataLimits<'_>,
    ) -> Result<String, BulkWriteError> {
        Err(BulkWriteError::Payload {
            source: serde_json::from_str::<JsonValue>("{").expect_err("a broken JSON document"),
        })
    }
}

pub(crate) type Cipher = StoredCipher<OsNonces, TracingDiagnostics>;

pub(crate) fn cipher() -> Cipher {
    StoredCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from("b1201-signing-key")),
            algorithm: Algorithm::Aes256Gcm,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

// the boundary B893 builds: fold the settings in, encrypt callback vars, and keep the original text on failure
pub(crate) struct CallbackFold {
    pub(crate) fallback: bool,
}

impl MetadataFold for CallbackFold {
    fn metadata_json(
        &self,
        metadata: Option<&BTreeMap<String, JsonData>>,
        _limits: MetadataLimits<'_>,
    ) -> Result<String, BulkWriteError> {
        let Some(fields) = metadata else {
            return Ok("null".to_owned());
        };
        let value = serde_json::to_value(JsonData::Object(fields.clone()))
            .map_err(|source| BulkWriteError::Payload { source })?;
        let stored: JsonValue = if self.fallback {
            value
        } else {
            transform_callback_vars(&value, &Transform::Encrypt(&cipher()))
        };
        serde_json::to_string(&stored).map_err(|source| BulkWriteError::Payload { source })
    }
}

#[derive(Default)]
pub(crate) struct FakeInvalidation {
    pub(crate) log: EventLog,
    failures: Mutex<BTreeSet<String>>,
}

impl FakeInvalidation {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn fail(&self, user_id: &str) {
        lock(&self.failures).insert(user_id.to_owned());
    }
}

#[async_trait]
impl MemberSpendInvalidation for FakeInvalidation {
    async fn invalidate(&self, user_id: &str, team_id: &str) -> Result<(), BulkWriteError> {
        self.log.push(format!("invalidate:{user_id}:{team_id}"));
        if !lock(&self.failures).contains(user_id) {
            return Ok(());
        }
        Err(STORE_FAILURE())
    }
}

#[derive(Clone)]
pub(crate) struct RecordingGauge {
    labels: Vec<(String, String)>,
    events: Arc<Mutex<Vec<String>>>,
}

impl Collector for RecordingGauge {
    fn labels(&self, labels: &[(&str, &str)]) -> Self {
        Self {
            labels: labels
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            events: Arc::clone(&self.events),
        }
    }

    fn update(&self, update: MetricUpdate) {
        if let MetricUpdate::Set(MetricValue::Finite(value)) = update {
            let rendered: Vec<String> = self
                .labels
                .iter()
                .map(|(name, label_value)| format!("{name}={label_value}"))
                .collect();
            lock(&self.events).push(format!("{}:{value}", rendered.join(",")));
        }
    }
}

pub(crate) fn recording_gauge() -> (GaugeField<RecordingGauge>, Arc<Mutex<Vec<String>>>) {
    let events: Arc<Mutex<Vec<String>>> = Arc::default();
    let gauge = GaugeField {
        metric_name: "litellm_team_members_metric",
        supported_labels: vec!["team".to_owned(), "team_alias".to_owned()],
        collector: RecordingGauge {
            labels: Vec::new(),
            events: Arc::clone(&events),
        },
    };
    (gauge, events)
}

pub(crate) fn metric_events(events: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    lock(events).clone()
}

pub(crate) fn labels(settings: &PrometheusLabelSettings) -> LabelSource<'_> {
    LabelSource::Values {
        settings,
        end_user_settings: EndUserCostTrackingSettings::default(),
    }
}

pub(crate) fn capture_log() -> (DefaultGuard, NamedTempFile) {
    let log = NamedTempFile::new().expect("a temporary log file");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(Arc::new(log.reopen().expect("the log file reopens")))
        .finish();
    (set_default(subscriber), log)
}

pub(crate) fn logged_text(log: &NamedTempFile) -> String {
    fs::read_to_string(log.path()).expect("the captured log text")
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}
