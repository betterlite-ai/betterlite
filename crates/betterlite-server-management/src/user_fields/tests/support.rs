use std::collections::BTreeMap;
use std::io;
use std::str;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, NoDefaultTeams, PortError};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::user_fields::Settings;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_rows::member::MemberRole;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::Number;
use tokio_util::task::TaskTracker;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use crate::member_request_contracts::members::OneOrMany;
use crate::password_policy::error::PasswordError;
use crate::ui_sessions::error::UiSessionError;
use crate::ui_sessions::ports::{BreachScreening, PasswordHashing};
use crate::user_fields::duplicates::{
    DuplicateField, DuplicateLookupError, DuplicateQuery, DuplicateUserLookup,
};
use crate::user_fields::membership::{
    OrganizationAddCall, OrganizationAddError, OrganizationMemberAdder, TeamAddCall, TeamAddError,
    TeamMemberAdder,
};
use crate::user_fields::projections::{OrgLookupRequest, OrgUserLookup, TeamIdsError, UserTeamRow};

pub(crate) fn caller(user_id: &str) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String(user_id.to_owned()));
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(crate) fn text(value: &str) -> JsonData {
    JsonData::String(value.to_owned())
}

pub(crate) fn number(value: f64) -> JsonData {
    JsonData::Number(Number::from_f64(value).unwrap())
}

pub(crate) fn fields(entries: &[(&str, JsonData)]) -> BTreeMap<String, JsonData> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

pub(crate) fn defaults(entries: &[(&str, JsonData)]) -> DefaultUserParams {
    let mut values = IndexMap::new();
    for (key, value) in entries {
        values.insert((*key).to_owned(), value.clone());
    }
    DefaultUserParams { values }
}

pub(crate) fn budget_settings(max_budget: Option<f64>, duration: Option<&str>) -> Settings {
    Settings {
        max_internal_user_budget: max_budget.and_then(Number::from_f64),
        internal_user_budget_duration: duration.map(str::to_owned),
    }
}

pub(crate) fn user(source: &str) -> LiteLLMUserTable {
    serde_json::from_str(source).unwrap()
}

pub(crate) fn caller_user_id(auth: &UserAPIKeyAuth) -> Option<String> {
    let encoded = serde_json::to_string(auth).unwrap();
    let parsed: JsonData = serde_json::from_str(&encoded).unwrap();
    let JsonData::Object(object) = parsed else {
        return None;
    };
    match object.get("user_id") {
        Some(JsonData::String(user_id)) => Some(user_id.clone()),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => None,
    }
}

pub(crate) struct RecordingHasher {
    pub hash: String,
    pub failure: bool,
    pub calls: Mutex<usize>,
}

#[async_trait]
impl PasswordHashing for RecordingHasher {
    async fn hash_password(&self, _password: &SecretString) -> Result<String, UiSessionError> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        *calls = calls.saturating_add(1);
        drop(calls);
        if self.failure {
            return Err(UiSessionError::InvalidMetadata);
        }
        Ok(self.hash.clone())
    }

    async fn verify_password(&self, _password: &SecretString, _stored: &str) -> bool {
        false
    }
}

pub(crate) struct RecordingBreach {
    pub failure: Option<PasswordError>,
    pub calls: Mutex<usize>,
}

#[async_trait]
impl BreachScreening for RecordingBreach {
    async fn validate_password_not_breached(
        &self,
        _password: &SecretString,
    ) -> Result<(), PasswordError> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        *calls = calls.saturating_add(1);
        drop(calls);
        self.failure
            .as_ref()
            .map_or(Ok(()), |error| Err(error.clone()))
    }
}

pub(crate) struct ScriptedDuplicates {
    pub stored: Option<String>,
    pub failure: bool,
    pub queries: Mutex<Vec<(DuplicateField, String)>>,
}

#[async_trait]
impl DuplicateUserLookup for ScriptedDuplicates {
    async fn existing_value(
        &self,
        query: &DuplicateQuery<'_>,
    ) -> Result<Option<String>, DuplicateLookupError> {
        self.queries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((query.field, query.value.to_owned()));
        if self.failure {
            return Err(DuplicateLookupError::Session(DbError::NoDbConnected));
        }
        Ok(self.stored.clone())
    }
}

pub(crate) struct RecordedOrganizationCall {
    pub organization_id: String,
    pub member_user_id: Option<String>,
    pub member_user_email: Option<String>,
    pub role: UserRole,
    pub caller: Option<String>,
    pub path: String,
}

fn push_call<T>(calls: &Mutex<Vec<T>>, recorded: T) {
    calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(recorded);
}

fn recorded_organization_call(call: &OrganizationAddCall<'_>) -> RecordedOrganizationCall {
    let Some(member) = (match &call.request.member {
        OneOrMany::One(member) => Some(member),
        OneOrMany::Many(members) => members.first(),
    }) else {
        panic!("the organization request carries a member");
    };
    RecordedOrganizationCall {
        organization_id: call.request.organization_id.clone(),
        member_user_id: member.base.user_id.clone(),
        member_user_email: member.base.user_email.clone(),
        role: member.role,
        caller: caller_user_id(call.caller),
        path: call.path.to_owned(),
    }
}

pub(crate) struct RecordingOrgAdder {
    pub failures: Vec<String>,
    pub calls: Mutex<Vec<RecordedOrganizationCall>>,
}

#[async_trait]
impl OrganizationMemberAdder for RecordingOrgAdder {
    async fn add_member(&self, call: OrganizationAddCall<'_>) -> Result<(), OrganizationAddError> {
        push_call(&self.calls, recorded_organization_call(&call));
        if self.failures.contains(&call.request.organization_id) {
            return Err(OrganizationAddError {
                message: "organization add failed".to_owned(),
            });
        }
        Ok(())
    }
}

pub(crate) enum ScriptedTeamFailure {
    Http { status: u16, message: String },
    Proxy { error_type: String, message: String },
    Other { message: String },
}

impl ScriptedTeamFailure {
    fn to_error(&self) -> TeamAddError {
        match self {
            Self::Http { status, message } => TeamAddError::Http {
                status: *status,
                message: message.clone(),
            },
            Self::Proxy {
                error_type,
                message,
            } => TeamAddError::Proxy {
                error_type: error_type.clone(),
                message: message.clone(),
            },
            Self::Other { message } => TeamAddError::Other {
                message: message.clone(),
            },
        }
    }
}

pub(crate) struct RecordedTeamCall {
    pub team_id: String,
    pub member_user_id: Option<String>,
    pub member_user_email: Option<String>,
    pub role: MemberRole,
    pub max_budget_in_team: Option<rust_decimal::Decimal>,
    pub budget_duration: Option<String>,
    pub allowed_models: Option<Vec<String>>,
    pub caller: Option<String>,
}

pub(crate) struct RecordingTeamAdder {
    pub failure: Option<ScriptedTeamFailure>,
    pub calls: Mutex<Vec<RecordedTeamCall>>,
}

fn recorded_team_call(call: &TeamAddCall<'_>) -> RecordedTeamCall {
    let (member_user_id, member_user_email, role) = match &call.request.member {
        OneOrMany::One(member) => (
            member.base.user_id.clone(),
            member.base.user_email.clone(),
            member.role.clone(),
        ),
        OneOrMany::Many(members) => {
            members
                .first()
                .map_or((None, None, MemberRole::User), |member| {
                    (
                        member.base.user_id.clone(),
                        member.base.user_email.clone(),
                        member.role.clone(),
                    )
                })
        }
    };
    RecordedTeamCall {
        team_id: call.request.team_id.clone(),
        member_user_id,
        member_user_email,
        role,
        max_budget_in_team: call.request.max_budget_in_team,
        budget_duration: call.request.budget_duration.clone(),
        allowed_models: call.request.allowed_models.clone(),
        caller: caller_user_id(call.caller),
    }
}

#[async_trait]
impl TeamMemberAdder for RecordingTeamAdder {
    async fn add_member(&self, call: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        push_call(&self.calls, recorded_team_call(call));
        self.failure
            .as_ref()
            .map_or(Ok(()), |failure| Err(failure.to_error()))
    }
}

pub(crate) struct ScriptedTeams {
    pub teams: Option<Vec<String>>,
    pub failure: bool,
}

#[async_trait]
impl UserTeamRow for ScriptedTeams {
    async fn teams_of(&self, _user_id: &str) -> Result<Option<Vec<String>>, TeamIdsError> {
        if self.failure {
            return Err(TeamIdsError::Session(DbError::NoDbConnected));
        }
        Ok(self.teams.clone())
    }
}

pub(crate) struct ScriptedOrgUsers {
    pub user: Option<LiteLLMUserTable>,
    pub failure: bool,
    pub requests: Mutex<Vec<(String, bool)>>,
}

#[async_trait]
impl OrgUserLookup for ScriptedOrgUsers {
    async fn get_user_object(
        &self,
        request: OrgLookupRequest<'_>,
    ) -> Result<Option<LiteLLMUserTable>, UserLookupError> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((request.user_id.to_owned(), request.user_id_upsert));
        if self.failure {
            return Err(UserLookupError::NoDatabase);
        }
        Ok(self.user.clone())
    }
}

pub(crate) struct RecordingLookupCache {
    pub reads: Mutex<Vec<String>>,
}

// the cache tier answers a miss, so a lookup with no store reports NoDatabase
#[async_trait]
impl UserCache for RecordingLookupCache {
    async fn read(&self, key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        self.reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(key.to_owned());
        Ok(None)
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
            "a lookup without upsert never computes a reset time",
        ))
    }
}

pub(crate) fn live_lookup(cache: &Arc<RecordingLookupCache>) -> UserLookup {
    UserLookup {
        cache: Arc::<RecordingLookupCache>::clone(cache),
        store: None,
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        db_cache_expiry: 5,
        budget_reset: Arc::new(UnusedReset),
        enrollment: Arc::new(NoDefaultTeams),
        tasks: TaskTracker::new(),
        defaults: None,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    }
}

#[derive(Clone, Default)]
pub(crate) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(crate) fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        str::from_utf8(&bytes).unwrap().to_owned()
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

// every level is kept, so a test can tell the debug line from the error line
pub(crate) fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(Level::DEBUG)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}
