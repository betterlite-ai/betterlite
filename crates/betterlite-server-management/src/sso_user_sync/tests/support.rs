#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, NoDefaultTeams, PortError};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::sso_types::identity::OpenIdIdentity;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::default_user_teams;
use betterlite_config::sections::user_fields;
use betterlite_config::sso_user_sync::Settings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::identity_rows::OptionalPayload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_user_writes::KeyUserWriteError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use tokio::sync::Barrier;
use tokio_util::task::TaskTracker;

use crate::key_create_caller::CreateCaller;
use crate::proxy_request_contracts::user::NewUserRequest;
use crate::sso_user_sync::identity::{SsoUserIdentity, SsoUserUpdateData};
use crate::sso_user_sync::insert::{SsoInsertFailure, SsoInsertOutcome, insert_sso_user};
use crate::sso_user_sync::service::{SsoSync, SsoUserInfo, SsoUserLookup};
use crate::sso_user_sync::values::SsoUserDefinedValues;
use crate::sso_user_sync::writes::SsoUserWrites;
use crate::user_fields::duplicates::{
    DuplicateField, DuplicateLookupError, DuplicateQuery, DuplicateUserLookup,
};
use crate::user_fields::membership::{
    OrganizationAddCall, OrganizationAddError, OrganizationMemberAdder, TeamAddCall, TeamAddError,
    TeamMemberAdder,
};
use crate::user_fields::projections::{TeamIdsError, UserTeamRow};
use crate::user_management::fields::Fields;
use crate::user_management::{CreateEffects, CreateRun, CreateSettings};

#[derive(Debug, thiserror::Error)]
#[error("injected generation failure")]
pub(super) struct TestFailure;

#[must_use]
pub(super) fn openid(role: Option<UserRole>, teams: &[&str]) -> OpenIdIdentity {
    OpenIdIdentity {
        id: Some("sso-1".to_owned()),
        email: Some("SSO@Example.COM".to_owned()),
        first_name: Some("Sso".to_owned()),
        last_name: Some("User".to_owned()),
        display_name: Some("Sso User".to_owned()),
        picture: None,
        provider: Some("okta".to_owned()),
        team_ids: teams.iter().map(|team| (*team).to_owned()).collect(),
        user_role: role,
        extra_fields: None,
    }
}

#[must_use]
pub(super) fn row(user_id: &str) -> LiteLLMUserTable {
    LiteLLMUserTable {
        user_id: user_id.to_owned(),
        user_alias: None,
        team_id: None,
        sso_user_id: None,
        organization_id: None,
        object_permission_id: None,
        password: None,
        password_reset_required: None,
        last_breach_check_at: None,
        teams: Vec::new(),
        user_role: None,
        max_budget: None,
        spend: Decimal::ZERO,
        user_email: None,
        models: Vec::new(),
        metadata: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        budget_duration: None,
        budget_reset_at: None,
        allowed_cache_controls: Vec::new(),
        policies: Vec::new(),
        model_spend: OptionalPayload::default(),
        model_max_budget: OptionalPayload::default(),
        created_at: None,
        updated_at: None,
        organization_memberships: None,
        object_permission: None,
    }
}

#[must_use]
pub(super) fn values(role: Option<&str>, budget: Option<Decimal>) -> SsoUserDefinedValues {
    SsoUserDefinedValues {
        models: Vec::new(),
        user_id: "sso-1".to_owned(),
        user_email: Some("SSO@Example.COM".to_owned()),
        user_role: role.map(str::to_owned),
        max_budget: budget,
        budget_duration: None,
    }
}

#[must_use]
pub(super) fn params(entries: Vec<(&str, JsonData)>) -> DefaultUserParams {
    let values: indexmap::IndexMap<String, JsonData> = entries
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    DefaultUserParams { values }
}

#[must_use]
pub(super) fn decimal(text: &str) -> Decimal {
    text.parse::<Decimal>().expect("a decimal fixture")
}

#[must_use]
pub(super) fn number_field(fields: &Fields, key: &str) -> Option<f64> {
    match fields.get(key) {
        Some(JsonData::Number(number)) => number.as_f64(),
        None
        | Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::String(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        ) => None,
    }
}

#[must_use]
pub(super) fn string_field<'fields>(fields: &'fields Fields, key: &str) -> Option<&'fields str> {
    match fields.get(key) {
        Some(JsonData::String(text)) => Some(text.as_str()),
        None
        | Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        ) => None,
    }
}

#[derive(Default)]
pub(super) struct FakeLookup {
    pub users: BTreeMap<String, LiteLLMUserTable>,
    pub calls: Mutex<Vec<(Option<String>, Option<String>)>>,
}

#[async_trait]
impl SsoUserLookup for FakeLookup {
    async fn find_user(
        &self,
        user_id: Option<&str>,
        email: Option<&str>,
    ) -> Option<LiteLLMUserTable> {
        self.calls
            .lock()
            .unwrap()
            .push((user_id.map(str::to_owned), email.map(str::to_owned)));
        user_id.and_then(|user_id| self.users.get(user_id).cloned())
    }
}

#[derive(Default)]
pub(super) struct FakeWrites {
    pub calls: Mutex<Vec<(String, SsoUserUpdateData)>>,
    pub fail: bool,
    pub order: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl SsoUserWrites for FakeWrites {
    async fn write_update(
        &self,
        user_id: &str,
        data: &SsoUserUpdateData,
    ) -> Result<(), KeyUserWriteError> {
        self.order.lock().unwrap().push(String::from("write"));
        self.calls
            .lock()
            .unwrap()
            .push((user_id.to_owned(), data.clone()));
        if self.fail {
            return Err(KeyUserWriteError::MissingField { field: "injected" });
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct FakeCache {
    pub cached: Option<LiteLLMUserTable>,
    pub writes: Mutex<Vec<(String, f64)>>,
    pub order: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl UserCache for FakeCache {
    async fn read(&self, _key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        Ok(self.cached.clone())
    }

    async fn write(
        &self,
        key: &str,
        _user: &LiteLLMUserTable,
        ttl: f64,
    ) -> Result<(), UserCacheError> {
        self.order.lock().unwrap().push(String::from("cache"));
        self.writes.lock().unwrap().push((key.to_owned(), ttl));
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        60.0
    }
}

pub(super) struct NoReset;

impl BudgetResetCalculator for NoReset {
    fn reset_time(&self, _budget_duration: &str) -> Result<Timestamp, PortError> {
        Err(PortError::new("a cached user needs no reset"))
    }
}

#[must_use]
pub(super) fn user_lookup(cached: Option<LiteLLMUserTable>) -> UserLookup {
    UserLookup {
        cache: Arc::new(FakeCache {
            cached,
            writes: Mutex::new(Vec::new()),
            order: Arc::new(Mutex::new(Vec::new())),
        }),
        store: None,
        cadence: Arc::new(Cadence::new(8, Arc::new(WallClock))),
        db_cache_expiry: 60,
        budget_reset: Arc::new(NoReset),
        enrollment: Arc::new(NoDefaultTeams),
        tasks: TaskTracker::new(),
        defaults: None,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("a redactor")),
    }
}

#[derive(Default)]
pub(super) struct FakeAdder {
    pub calls: Mutex<Vec<(String, String)>>,
    pub failing: BTreeSet<String>,
    pub barrier: Option<Arc<Barrier>>,
}

#[async_trait]
impl TeamMemberAdder for FakeAdder {
    async fn add_member(&self, call: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        let team_id = call.request.team_id.clone();
        let caller = serde_json::to_value(call.caller).unwrap_or_default();
        let role = caller
            .get("user_role")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_owned();
        self.calls.lock().unwrap().push((role, team_id.clone()));
        if let Some(barrier) = &self.barrier {
            barrier.wait().await;
        }
        if self.failing.contains(&team_id) {
            return Err(TeamAddError::Other {
                message: "injected team failure".to_owned(),
            });
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct TestRun {
    pub sent: Mutex<Fields>,
    pub generate_calls: Mutex<u32>,
    pub duplicate: Option<DuplicateField>,
}

#[async_trait]
impl CreateEffects for TestRun {
    type Error = TestFailure;

    async fn object_permission(&self, fields: &mut Fields) -> Result<(), TestFailure> {
        fields.insert(
            "object_permission_id".to_owned(),
            JsonData::String("grants".to_owned()),
        );
        Ok(())
    }

    async fn generate_user(&self, fields: &Fields) -> Result<Fields, TestFailure> {
        *self.generate_calls.lock().unwrap() += 1;
        *self.sent.lock().unwrap() = fields.clone();
        Ok(Fields::from([
            (
                "user_id".to_owned(),
                JsonData::String("created-user".to_owned()),
            ),
            ("token".to_owned(), JsonData::String("raw-key".to_owned())),
        ]))
    }

    fn schedule_hook(&self, _request: &NewUserRequest, _response: &Fields, _auth: &UserAPIKeyAuth) {
    }
}

#[async_trait]
impl DuplicateUserLookup for TestRun {
    async fn existing_value(
        &self,
        query: &DuplicateQuery<'_>,
    ) -> Result<Option<String>, DuplicateLookupError> {
        Ok((self.duplicate == Some(query.field)).then(|| query.value.to_owned()))
    }
}

#[async_trait]
impl UserTeamRow for TestRun {
    async fn teams_of(&self, _user_id: &str) -> Result<Option<Vec<String>>, TeamIdsError> {
        Ok(Some(Vec::new()))
    }
}

#[async_trait]
impl TeamMemberAdder for TestRun {
    async fn add_member(&self, _call: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        Ok(())
    }
}

#[async_trait]
impl OrganizationMemberAdder for TestRun {
    async fn add_member(&self, _call: OrganizationAddCall<'_>) -> Result<(), OrganizationAddError> {
        Ok(())
    }
}

pub(super) async fn insert(
    harness: &TestRun,
    identity: SsoUserIdentity<'_>,
    values: Option<&SsoUserDefinedValues>,
    settings: &Settings,
) -> Result<SsoInsertOutcome, SsoInsertFailure> {
    let fields = user_fields::Settings::default();
    let teams = default_user_teams::Settings::default();
    let reset = BudgetResetSettings::default();
    let zones = TimeZoneDatabase::from_env();
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(Fields::new())).unwrap();
    let caller = CreateCaller::from_auth(&auth).unwrap();
    let now: DateTime<Utc> = "2026-01-01T00:00:00Z".parse().unwrap();
    let run = CreateRun {
        effects: harness,
        duplicates: Some(harness),
        team_rows: harness,
        team_adder: harness,
        org_adder: harness,
        auth: &auth,
        caller: &caller,
        settings: CreateSettings {
            fields: &fields,
            defaults: None,
            teams: &teams,
            reset: &reset,
            clocks: ResetClocks {
                reset_now: now,
                calendar_now: now,
                calendar_timezone: None,
            },
            zones: &zones,
        },
    };
    insert_sso_user(&run, identity, values, settings).await
}

pub(super) async fn user_info(
    sync: &SsoSync<'_>,
    harness: &TestRun,
    identity: SsoUserIdentity<'_>,
    alternate_user_id: Option<&str>,
    values: Option<SsoUserDefinedValues>,
) -> SsoUserInfo {
    let fields = user_fields::Settings::default();
    let teams = default_user_teams::Settings::default();
    let reset = BudgetResetSettings::default();
    let zones = TimeZoneDatabase::from_env();
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(Fields::new())).unwrap();
    let caller = CreateCaller::from_auth(&auth).unwrap();
    let now: DateTime<Utc> = "2026-01-01T00:00:00Z".parse().unwrap();
    let run = CreateRun {
        effects: harness,
        duplicates: Some(harness),
        team_rows: harness,
        team_adder: harness,
        org_adder: harness,
        auth: &auth,
        caller: &caller,
        settings: CreateSettings {
            fields: &fields,
            defaults: None,
            teams: &teams,
            reset: &reset,
            clocks: ResetClocks {
                reset_now: now,
                calendar_now: now,
                calendar_timezone: None,
            },
            zones: &zones,
        },
    };
    sync.get_user_info(&run, identity, alternate_user_id, values)
        .await
}
