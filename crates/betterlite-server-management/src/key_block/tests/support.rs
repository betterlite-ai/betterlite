use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::team::TeamBase;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_base::audit_events::callbacks::AuditCallbackConfig;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::AuditSettings;
use betterlite_server_base::audit_events::sink::AuditClock;
use betterlite_server_base::team_access::access::OrgRoles;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use chrono::{DateTime, FixedOffset, TimeZone as _, Utc};
use rust_decimal::Decimal;

use super::super::error::KeyBlockError;
use super::super::ports::{KeyBlockStore, KeyBlockTeams, KeyCacheInvalidation, UpdatedToken};
use crate::key_create_caller::CreateCaller;
use crate::key_events::audit::{KeyAuditScheduler, KeyEventAudit};

pub(super) fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap()
}

pub(super) fn token(hash: &str, team_id: Option<&str>) -> LiteLLMVerificationToken {
    let mut row = JsonMap::new();
    row.insert(String::from("token"), JsonValue::String(hash.to_owned()));
    row.insert(
        String::from("user_id"),
        JsonValue::String(String::from("owner")),
    );
    row.insert(
        String::from("team_id"),
        team_id.map_or(JsonValue::Null, |id| JsonValue::String(id.to_owned())),
    );
    serde_json::from_value(JsonValue::Object(row)).expect("a key row")
}

// the update's answer for a scripted store: the row with no policies column
pub(super) fn updated(row: LiteLLMVerificationToken) -> UpdatedToken {
    UpdatedToken {
        token: row,
        policies: Vec::new(),
    }
}

pub(super) fn caller(user_id: &str, role: Option<&str>, api_key: &str) -> CreateCaller {
    let mut body = JsonMap::new();
    body.insert(
        String::from("user_id"),
        JsonValue::String(user_id.to_owned()),
    );
    body.insert(
        String::from("user_role"),
        role.map_or(JsonValue::Null, |text| JsonValue::String(text.to_owned())),
    );
    body.insert(
        String::from("api_key"),
        JsonValue::String(api_key.to_owned()),
    );
    body.insert(String::from("metadata"), JsonValue::Object(JsonMap::new()));
    serde_json::from_value(JsonValue::Object(body)).expect("a caller")
}

pub(super) fn team_caller(user_id: &str, role: Option<&str>) -> TeamCaller {
    let parsed = role.map(|text| text.parse::<UserRole>().expect("a role"));
    TeamCaller {
        user_id: Some(user_id.to_owned()),
        user_role: parsed,
        team_id: None,
        team_service_account: false,
    }
}

pub(super) fn team(
    team_id: &str,
    organization_id: Option<&str>,
    admin: Option<&str>,
) -> TeamBase<String> {
    let members: Vec<JsonValue> = admin
        .map(|user_id| vec![team_admin(user_id)])
        .unwrap_or_default();
    let mut row = JsonMap::new();
    row.insert(
        String::from("team_id"),
        JsonValue::String(team_id.to_owned()),
    );
    row.insert(
        String::from("organization_id"),
        organization_id.map_or(JsonValue::Null, |id| JsonValue::String(id.to_owned())),
    );
    row.insert(
        String::from("members_with_roles"),
        JsonValue::Array(members),
    );
    serde_json::from_value(JsonValue::Object(row)).expect("a team row")
}

fn team_admin(user_id: &str) -> JsonValue {
    let mut member = JsonMap::new();
    member.insert(
        String::from("user_id"),
        JsonValue::String(user_id.to_owned()),
    );
    member.insert(
        String::from("role"),
        JsonValue::String(String::from("admin")),
    );
    JsonValue::Object(member)
}

// VerificationTokenRepository as a scripted sequence: each find pops its scripted answer
pub(super) struct ScriptedStore {
    pub finds: Mutex<Vec<Option<LiteLLMVerificationToken>>>,
    pub find_calls: Mutex<Vec<String>>,
    pub updated: Mutex<Option<UpdatedToken>>,
    pub updates: Mutex<Vec<(String, bool, DateTime<Utc>)>>,
    pub update_error: Mutex<Option<KeyBlockError>>,
    pub audit_probe: Option<Arc<Mutex<usize>>>,
    pub audit_count_at_update: Mutex<Option<usize>>,
}

impl ScriptedStore {
    pub(super) fn new(finds: Vec<Option<LiteLLMVerificationToken>>) -> Self {
        Self {
            finds: Mutex::new(finds),
            find_calls: Mutex::new(Vec::new()),
            updated: Mutex::new(None),
            updates: Mutex::new(Vec::new()),
            update_error: Mutex::new(None),
            audit_probe: None,
            audit_count_at_update: Mutex::new(None),
        }
    }

    pub(super) fn with_audit_probe(mut self, probe: Arc<Mutex<usize>>) -> Self {
        self.audit_probe = Some(probe);
        self
    }

    pub(super) fn find_count(&self) -> usize {
        self.find_calls.lock().expect("a lock").len()
    }

    pub(super) fn update_count(&self) -> usize {
        self.updates.lock().expect("a lock").len()
    }
}

#[async_trait]
impl KeyBlockStore for ScriptedStore {
    async fn find(&self, hash: &str) -> Result<Option<LiteLLMVerificationToken>, KeyBlockError> {
        self.find_calls
            .lock()
            .expect("a lock")
            .push(hash.to_owned());
        let mut finds = self.finds.lock().expect("a lock");
        if finds.is_empty() {
            return Ok(None);
        }
        Ok(finds.remove(0))
    }

    async fn update_blocked(
        &self,
        hash: &str,
        blocked: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<UpdatedToken>, KeyBlockError> {
        if let Some(probe) = &self.audit_probe {
            let count = *probe.lock().expect("a lock");
            *self.audit_count_at_update.lock().expect("a lock") = Some(count);
        }
        self.updates
            .lock()
            .expect("a lock")
            .push((hash.to_owned(), blocked, now));
        let scripted_error = self.update_error.lock().expect("a lock").take();
        if let Some(error) = scripted_error {
            return Err(error);
        }
        Ok(self.updated.lock().expect("a lock").clone())
    }
}

pub(super) struct FakeTeams {
    pub teams: BTreeMap<String, TeamBase<String>>,
    pub loads: Mutex<Vec<String>>,
}

impl FakeTeams {
    pub(super) fn new(teams: Vec<TeamBase<String>>) -> Self {
        let mut by_id = BTreeMap::new();
        for row in teams {
            by_id.insert(row.team_id.clone(), row);
        }
        Self {
            teams: by_id,
            loads: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn load_count(&self) -> usize {
        self.loads.lock().expect("a lock").len()
    }
}

#[async_trait]
impl KeyBlockTeams for FakeTeams {
    async fn load(&self, team_id: &str) -> Result<TeamBase<String>, KeyBlockError> {
        self.loads.lock().expect("a lock").push(team_id.to_owned());
        self.teams
            .get(team_id)
            .cloned()
            .ok_or_else(|| KeyBlockError::AccessKeyNotFound {
                hash: String::from("missing-team"),
            })
    }
}

pub(super) struct FakeOrgRoles {
    pub admins: Vec<(String, String)>,
}

#[async_trait]
impl OrgRoles for FakeOrgRoles {
    async fn is_org_admin(
        &self,
        user_id: &str,
        organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(self
            .admins
            .iter()
            .any(|(user, organization)| user == user_id && organization == organization_id))
    }
}

pub(super) struct FakeInvalidation {
    pub calls: Mutex<Vec<String>>,
    pub fail: bool,
}

impl FakeInvalidation {
    pub(super) fn ok() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail: false,
        }
    }

    pub(super) fn failing() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail: true,
        }
    }

    pub(super) fn call_count(&self) -> usize {
        self.calls.lock().expect("a lock").len()
    }
}

#[async_trait]
impl KeyCacheInvalidation for FakeInvalidation {
    async fn delete_cache_key_object(&self, hashed_token: &str) -> Result<(), InvalidationError> {
        self.calls
            .lock()
            .expect("a lock")
            .push(hashed_token.to_owned());
        if self.fail {
            return Err(InvalidationError::SpendOutOfRange(Decimal::ZERO));
        }
        Ok(())
    }
}

pub(super) struct RecordingScheduler {
    pub records: Arc<Mutex<Vec<AuditLogRecord>>>,
    pub scheduled: Arc<Mutex<usize>>,
}

impl KeyAuditScheduler for RecordingScheduler {
    fn schedule(&self, record: AuditLogRecord) {
        let mut scheduled = self.scheduled.lock().expect("a lock");
        *scheduled = scheduled.saturating_add(1);
        drop(scheduled);
        self.records.lock().expect("a lock").push(record);
    }
}

struct ToggleSettings {
    enabled: bool,
}

impl AuditSettings for ToggleSettings {
    fn is_audit_logging_enabled(&self, _explicit: Option<bool>) -> bool {
        self.enabled
    }

    fn audit_log_callbacks(&self) -> &[AuditCallbackConfig] {
        &[]
    }

    fn s3_audit_callback_params(&self) -> Option<&JsonValue> {
        None
    }
}

struct FixedClock;

impl AuditClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        now().fixed_offset()
    }
}

pub(super) struct AuditHarness {
    pub audit: KeyEventAudit,
    pub records: Arc<Mutex<Vec<AuditLogRecord>>>,
    pub scheduled: Arc<Mutex<usize>>,
}

pub(super) fn audit_harness(enabled: bool) -> AuditHarness {
    let records = Arc::new(Mutex::new(Vec::new()));
    let scheduled = Arc::new(Mutex::new(0_usize));
    AuditHarness {
        audit: KeyEventAudit {
            settings: Arc::new(ToggleSettings { enabled }),
            clock: Arc::new(FixedClock),
            new_id: Arc::new(|| String::from("audit-id-1")),
            scheduler: Arc::new(RecordingScheduler {
                records: Arc::clone(&records),
                scheduled: Arc::clone(&scheduled),
            }),
            litellm_proxy_admin_name: Some(String::from("litellm")),
        },
        records,
        scheduled,
    }
}
