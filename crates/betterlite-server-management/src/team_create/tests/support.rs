use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::auth_user_lookup::ports::{
    BudgetResetCalculator, DefaultTeamEnrollment, NoDefaultTeams, PortError,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::team_create::Settings as LegacyDefaults;
use betterlite_config::sections::team_fields::Settings as TeamFieldsSettings;
use betterlite_config::sections::team_limits::Settings as TeamLimitSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredCipher};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use crate::member_request_contracts::callbacks::TeamCallbackMetadata;
use crate::proxy_request_contracts::budget::BudgetNewRequest;
use crate::team_callback_policy::error::TeamCallbackError;
use crate::team_callbacks::cipher::{CallbackVarsCipher, CipherError};
use crate::team_fields::validation::TeamMetadataValidatorRegistry;
use crate::team_member_budgets::error::{BudgetWriteError, TeamMemberBudgetError};
use crate::team_member_budgets::ports::{BudgetIdGenerator, MemberBudgetWrites};
use crate::team_parent_limits::request::TeamLimitRequest;
use crate::team_request_contracts::create::NewTeamRequest;

use super::super::error::TeamCreateError;
use super::super::ports::{InsertedTeam, TeamCreateAudit, TeamCreateAuditEntry, TeamCreateBackend};
use super::super::service::{TeamCreateCall, TeamCreatePorts, TeamCreateSettings};

pub const KEY: &str = "team-create-tests-key";

pub fn json(text: &str) -> JsonData {
    serde_json::from_str(text).expect("the case value is JSON")
}

pub fn request(text: &str) -> NewTeamRequest {
    NewTeamRequest::from_value(&json(text)).expect("a decodable team request")
}

pub fn caller(text: &str) -> UserAPIKeyAuth {
    let JsonData::Object(fields) = json(text) else {
        panic!("a caller fixture is an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("a caller")
}

pub fn admin() -> UserAPIKeyAuth {
    caller(r#"{"user_id":"admin","user_role":"proxy_admin"}"#)
}

pub fn ordinary(user_id: &str) -> UserAPIKeyAuth {
    caller(&format!(
        r#"{{"user_id":"{user_id}","user_role":"internal_user"}}"#
    ))
}

pub fn principal(admin_access: bool) -> Principal {
    let text = if admin_access {
        r#"{"principal_type":"human","subject":"admin","roles":["platform_admin"],"auth_method":"api_key"}"#
    } else {
        r#"{"principal_type":"human","subject":"caller","roles":[],"auth_method":"api_key"}"#
    };
    serde_json::from_str(text).expect("a principal")
}

pub fn organization(text: &str) -> OrganizationTable {
    serde_json::from_str(text).expect("an organization row")
}

pub fn cipher() -> DbCipher {
    with_signing_key(Some(SecretString::from(KEY.to_owned())))
}

pub fn failing_cipher() -> DbCipher {
    with_signing_key(None)
}

fn with_signing_key(signing_key: Option<SecretString>) -> DbCipher {
    StoredCipher {
        settings: CipherSettings {
            signing_key,
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

#[derive(Default)]
pub struct FakeBackend {
    pub has_database: bool,
    pub existing_team: Option<String>,
    pub organization: Option<OrganizationTable>,
    pub org_rejection: Option<String>,
    pub org_checks: Mutex<usize>,
    pub alias_actors: Mutex<Vec<String>>,
    pub permission_checks: Mutex<usize>,
    pub inserted: Mutex<Option<BTreeMap<String, JsonData>>>,
    pub added_rosters: Mutex<Vec<Vec<Member>>>,
}

impl FakeBackend {
    pub fn with_database() -> Self {
        Self {
            has_database: true,
            existing_team: None,
            organization: None,
            org_rejection: None,
            org_checks: Mutex::new(0),
            alias_actors: Mutex::new(Vec::new()),
            permission_checks: Mutex::new(0),
            inserted: Mutex::new(None),
            added_rosters: Mutex::new(Vec::new()),
        }
    }

    pub fn inserted_team(&self) -> BTreeMap<String, JsonData> {
        self.inserted
            .lock()
            .unwrap()
            .clone()
            .expect("the team insert")
    }

    pub fn added_roster(&self) -> Vec<Member> {
        let rosters = self.added_rosters.lock().unwrap();
        rosters.first().cloned().expect("the member roster")
    }
}

#[async_trait]
impl TeamCreateBackend for FakeBackend {
    fn has_database(&self) -> bool {
        self.has_database
    }

    async fn team_exists(&self, team_id: &str) -> Result<bool, TeamCreateError> {
        Ok(self.existing_team.as_deref() == Some(team_id))
    }

    async fn organization(
        &self,
        _organization_id: &str,
    ) -> Result<Option<OrganizationTable>, TeamCreateError> {
        Ok(self.organization.clone())
    }

    async fn check_org_limits(
        &self,
        _organization: &OrganizationTable,
        _request: &TeamLimitRequest<'_>,
    ) -> Result<(), TeamCreateError> {
        *self.org_checks.lock().unwrap() += 1;
        match &self.org_rejection {
            Some(message) => Err(TeamCreateError::Http {
                status: 400,
                message: message.clone(),
            }),
            None => Ok(()),
        }
    }

    async fn create_model_alias(
        &self,
        _aliases: &BTreeMap<String, JsonData>,
        actor: &str,
    ) -> Result<i64, TeamCreateError> {
        self.alias_actors.lock().unwrap().push(actor.to_owned());
        Ok(7)
    }

    async fn set_object_permission(
        &self,
        _fields: &mut BTreeMap<String, JsonData>,
        _is_proxy_admin: bool,
    ) -> Result<(), TeamCreateError> {
        *self.permission_checks.lock().unwrap() += 1;
        Ok(())
    }

    async fn insert_team(
        &self,
        fields: BTreeMap<String, JsonData>,
    ) -> Result<InsertedTeam, TeamCreateError> {
        *self.inserted.lock().unwrap() = Some(fields.clone());
        let team = LiteLLMTeamTable::try_from(JsonData::Object(fields))
            .map_err(|error| TeamCreateError::Failure(error.to_string()))?;
        Ok(InsertedTeam {
            team,
            affected_access_groups: Vec::new(),
        })
    }

    async fn invalidate_access_groups(&self, _groups: &[String]) -> Result<(), TeamCreateError> {
        Ok(())
    }

    async fn add_members(
        &self,
        team: &mut LiteLLMTeamTable,
        roster: &[Member],
        _caller: &UserAPIKeyAuth,
        _proxy_admin_name: &str,
    ) -> Result<(), TeamCreateError> {
        self.added_rosters.lock().unwrap().push(roster.to_vec());
        team.fields.base.members_with_roles = roster.to_vec();
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct RecordedAudit {
    pub object_id: String,
    pub after_value: String,
    pub litellm_changed_by: Option<String>,
    pub caller: CallerIdentity,
}

#[derive(Default)]
pub struct FakeAudit {
    pub enabled: bool,
    pub entries: Mutex<Vec<RecordedAudit>>,
}

impl FakeAudit {
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            entries: Mutex::new(Vec::new()),
        }
    }

    pub fn only_entry(&self) -> RecordedAudit {
        let entries = self.entries.lock().unwrap();
        entries.first().cloned().expect("an audit event")
    }
}

impl TeamCreateAudit for FakeAudit {
    fn is_enabled(&self) -> bool {
        self.enabled
    }

    fn schedule(&self, entry: &TeamCreateAuditEntry<'_>) {
        self.entries.lock().unwrap().push(RecordedAudit {
            object_id: entry.object_id.to_owned(),
            after_value: entry.after_value.to_owned(),
            litellm_changed_by: entry.litellm_changed_by.map(str::to_owned),
            caller: entry.caller.clone(),
        });
    }
}

pub struct FakeBudgetWrites {
    pub id: String,
    pub rejection: Option<String>,
    pub requests: Mutex<Vec<BudgetNewRequest>>,
}

impl FakeBudgetWrites {
    pub fn created(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            rejection: None,
            requests: Mutex::new(Vec::new()),
        }
    }

    pub fn rejecting(detail: &str) -> Self {
        Self {
            id: String::new(),
            rejection: Some(detail.to_owned()),
            requests: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl MemberBudgetWrites for FakeBudgetWrites {
    async fn new_budget(&self, request: BudgetNewRequest) -> Result<String, TeamMemberBudgetError> {
        self.requests.lock().unwrap().push(request);
        match &self.rejection {
            Some(detail) => Err(TeamMemberBudgetError::Budget(BudgetWriteError::Rejected {
                detail: detail.clone(),
            })),
            None => Ok(self.id.clone()),
        }
    }

    async fn update_budget(
        &self,
        _request: BudgetNewRequest,
    ) -> Result<String, TeamMemberBudgetError> {
        Ok(self.id.clone())
    }
}

pub struct FixedIds;

impl BudgetIdGenerator for FixedIds {
    fn hex(&self) -> String {
        String::from("memberbudgethex")
    }
}

pub struct RecordingCache {
    pub user: Option<LiteLLMUserTable>,
    pub reads: Mutex<Vec<String>>,
}

impl RecordingCache {
    pub fn with_user(user: Option<LiteLLMUserTable>) -> Self {
        Self {
            user,
            reads: Mutex::new(Vec::new()),
        }
    }

    pub fn read_count(&self) -> usize {
        self.reads.lock().unwrap().len()
    }
}

#[async_trait]
impl UserCache for RecordingCache {
    async fn read(&self, key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        self.reads.lock().unwrap().push(key.to_owned());
        Ok(self.user.clone())
    }

    async fn write(
        &self,
        _key: &str,
        _user: &LiteLLMUserTable,
        _ttl: f64,
    ) -> Result<(), UserCacheError> {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        60.0_f64
    }
}

struct UnusedReset;

impl BudgetResetCalculator for UnusedReset {
    fn reset_time(&self, _budget_duration: &str) -> Result<Timestamp, PortError> {
        Err(PortError::new(
            "a create without upsert never computes a reset time",
        ))
    }
}

pub fn lookup(cache: &Arc<RecordingCache>) -> UserLookup {
    let cache_port: Arc<dyn UserCache> = Arc::<RecordingCache>::clone(cache);
    let enrollment: Arc<dyn DefaultTeamEnrollment> = Arc::new(NoDefaultTeams);
    UserLookup {
        cache: cache_port,
        store: None,
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        db_cache_expiry: 5,
        budget_reset: Arc::new(UnusedReset),
        enrollment,
        tasks: TaskTracker::new(),
        defaults: None,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    }
}

pub fn user_row(max_budget: Option<Decimal>) -> LiteLLMUserTable {
    let budget = max_budget.map_or_else(|| String::from("null"), |value| value.to_string());
    let text = format!(
        r#"{{"user_id":"caller","user_email":null,"teams":[],"models":[],"max_budget":{budget}}}"#
    );
    serde_json::from_str(&text).expect("a user row")
}

pub struct Environment {
    pub backend: FakeBackend,
    pub audit: FakeAudit,
    pub budget_writes: FakeBudgetWrites,
    pub ids: FixedIds,
    pub cache: Arc<RecordingCache>,
    pub team_limits: TeamLimitSettings,
    pub legacy: LegacyDefaults,
    pub budget_reset: BudgetResetSettings,
    pub metadata_validators: TeamMetadataValidatorRegistry,
    pub metadata_settings: TeamFieldsSettings,
    pub now: DateTime<Utc>,
    pub zones: TimeZoneDatabase,
}

impl Environment {
    pub fn new(backend: FakeBackend) -> Self {
        Self {
            backend,
            audit: FakeAudit::default(),
            budget_writes: FakeBudgetWrites::created("member-budget-id"),
            ids: FixedIds,
            cache: Arc::new(RecordingCache::with_user(None)),
            team_limits: TeamLimitSettings::default(),
            legacy: LegacyDefaults::default(),
            budget_reset: BudgetResetSettings::default(),
            metadata_validators: TeamMetadataValidatorRegistry::default(),
            metadata_settings: TeamFieldsSettings::default(),
            now: "2026-01-02T03:04:05Z".parse().expect("a fixed instant"),
            zones: TimeZoneDatabase::from_env(),
        }
    }

    pub async fn run<E>(
        &self,
        request: &NewTeamRequest,
        caller: &UserAPIKeyAuth,
        principal: &Principal,
        cipher: &E,
    ) -> Result<LiteLLMTeamTable, TeamCreateError>
    where
        E: CallbackVarsCipher,
    {
        let users = lookup(&self.cache);
        let ports = TeamCreatePorts {
            backend: &self.backend,
            budget_writes: &self.budget_writes,
            budget_ids: &self.ids,
            users: &users,
            cipher,
            audit: &self.audit,
        };
        let settings = TeamCreateSettings {
            team_limits: &self.team_limits,
            legacy_defaults: &self.legacy,
            budget_reset: &self.budget_reset,
            clocks: ResetClocks {
                reset_now: self.now,
                calendar_now: self.now,
                calendar_timezone: None,
            },
            timezone_database: &self.zones,
            models: None,
            configured: None,
            metadata_validators: &self.metadata_validators,
            metadata_settings: &self.metadata_settings,
            proxy_admin_name: "litellm_proxy_admin",
            now: self.now,
        };
        super::super::service::create_team(
            &ports,
            &settings,
            TeamCreateCall {
                request,
                caller,
                principal,
                litellm_changed_by: None,
            },
        )
        .await
    }
}

pub struct RecordingCipher {
    pub fail: bool,
    pub calls: Mutex<Vec<Json>>,
}

impl RecordingCipher {
    pub fn encrypting() -> Self {
        Self {
            fail: false,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn failing() -> Self {
        Self {
            fail: true,
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl CallbackVarsCipher for RecordingCipher {
    fn encrypt(&self, metadata: &Json) -> Result<Json, CipherError> {
        self.calls.lock().unwrap().push(metadata.clone());
        if self.fail {
            return Err(CipherError);
        }
        let mut encrypted = metadata.clone();
        if let Json::Object(fields) = &mut encrypted {
            if let Some(Json::Text(owner)) = fields.get("owner") {
                let sealed = format!("sealed:{owner}");
                fields.insert(String::from("owner"), Json::Text(sealed));
            }
        }
        Ok(encrypted)
    }

    fn decrypt(&self, _metadata: &Json) -> Result<Json, CipherError> {
        Err(CipherError)
    }

    fn resolve(&self, _metadata: &Json) -> Result<TeamCallbackMetadata, TeamCallbackError> {
        Ok(TeamCallbackMetadata::default())
    }
}
