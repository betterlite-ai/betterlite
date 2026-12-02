use std::collections::{BTreeMap, VecDeque};
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable, Timestamp};
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset, Utc};
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_budgets::alerts::{BudgetAlert, BudgetAlertSink as AlertSink};
use crate::auth_key_budgets::money::Money;
use crate::auth_key_budgets::spend::{SpendReadError, SpendReader};
use crate::auth_key_validation::ValidationRequest;
use crate::auth_key_validation::ports::{
    Dependencies, EndUserModelBudgetLimiter, GlobalSpendSource as GlobalSpend, KeyAccessEnforcer,
    KeyBudgetFallback, ProjectSnapshot, ProjectSource, ProxyAlertSink as ProxyAlerts,
    ProxyBudgetEvent, ReferencedObjects, RequestModels, TeamLookup,
    TeamMemberSource as MemberSource, TeamSnapshot, TeamSource,
    UnresolvableTeamPermissions as Permissions, ZeroCostProbe,
};
use crate::auth_model_budgets::end_user::EndUserParams;
use crate::auth_model_budgets::limits::UserModelBudgetLimiter;
use crate::auth_request_models::RequestedModels;
use crate::auth_user_lookup::cache::{UserCache, UserCacheError};
use crate::auth_user_lookup::cadence::{Cadence, WallClock};
use crate::auth_user_lookup::lookup::UserLookup;
use crate::auth_user_lookup::ports::{BudgetResetCalculator, NoDefaultTeams, PortError};
use crate::auth_user_lookup::rows::UserCreateData;
use crate::auth_user_lookup::store::{UserStore, UserStoreError};
use crate::budget_primitives::window_start::DurationParser;
use crate::current_spend::SpendQuery;
use crate::key_context::service::{AuthServiceEvent, AuthServiceSink};
use crate::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

pub(crate) const START: &str = "2026-06-01T12:00:00+00:00";
pub(crate) const ADMIN_NAME: &str = "default_user_id";
pub(crate) const MINIMUM_KEY_LENGTH: i64 = 16;

pub(crate) fn instant(text: &str) -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339(text).expect("the fixture timestamp is RFC 3339")
}

pub(crate) fn dec(value: i64) -> Decimal {
    Decimal::from(value)
}

pub(crate) fn dec_text(text: &str) -> Decimal {
    text.parse().expect("the fixture decimal parses")
}

pub(crate) fn key(fields: &str) -> UserAPIKeyAuth {
    let JsonData::Object(map) = json(fields) else {
        panic!("the token fields must be an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(map)).expect("the fixture token parses")
}

pub(crate) fn json(text: &str) -> JsonData {
    serde_json::from_str(text).expect("the fixture json parses")
}

pub(crate) fn payload(text: &str) -> Payload {
    let JsonData::Object(fields) = json(text) else {
        panic!("the fixture payload must be an object");
    };
    Payload(fields)
}

pub(crate) fn validation_request(token: Option<UserAPIKeyAuth>) -> ValidationRequest {
    ValidationRequest {
        token,
        presented_key: None,
        request_data: JsonObject::new(),
        route: "/chat/completions".to_owned(),
        start_time: instant(START),
        parent_otel_span: None,
        end_user_params: EndUserParams::default(),
        end_user_object: None,
    }
}

pub(crate) struct FixedClock(pub(crate) DateTime<FixedOffset>);

impl Default for FixedClock {
    fn default() -> Self {
        Self(instant(START))
    }
}

impl SuccessClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.0
    }
}

pub(crate) struct FixedDurations;

impl DurationParser for FixedDurations {
    fn seconds(&self, spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        match spec {
            "1m" => Some(60_i64),
            "1h" => Some(3_600_i64),
            _ => None,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct EventLog(Arc<Mutex<Vec<String>>>);

impl EventLog {
    pub(crate) fn push(&self, event: &str) {
        self.0.lock().unwrap().push(event.to_owned());
    }

    pub(crate) fn events(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

#[derive(Default)]
pub(crate) struct AccessFake {
    pub(crate) log: EventLog,
    pub(crate) failure: Mutex<Option<AuthFailure>>,
}

impl AccessFake {
    pub(crate) fn refuse(&self, message: &str) {
        *self.failure.lock().unwrap() = Some(AuthFailure::Other {
            message: message.to_owned(),
            param: None,
        });
    }
}

#[async_trait]
impl KeyAccessEnforcer for AccessFake {
    async fn enforce(
        &self,
        _token: &UserAPIKeyAuth,
        _request_data: &mut JsonObject,
        _route: &str,
    ) -> Result<(), AuthFailure> {
        self.log.push("access");
        let scripted_failure = self.failure.lock().unwrap().take();
        if let Some(failure) = scripted_failure {
            return Err(failure);
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct PrefetchFake {
    pub(crate) log: EventLog,
}

#[async_trait]
impl ReferencedObjects for PrefetchFake {
    async fn prefetch(&self, _token: &UserAPIKeyAuth, _end_user_id: Option<&str>) {
        self.log.push("prefetch");
    }
}

#[derive(Default)]
pub(crate) struct ModelsFake {
    answers: Mutex<VecDeque<Option<RequestedModels>>>,
    pub(crate) calls: Mutex<Vec<Option<String>>>,
}

impl ModelsFake {
    pub(crate) fn script(&self, model: Option<RequestedModels>) {
        self.answers.lock().unwrap().push_back(model);
    }
}

impl RequestModels for ModelsFake {
    fn model(
        &self,
        _request_data: &JsonObject,
        _route: &str,
        team_id: Option<&str>,
    ) -> Result<Option<RequestedModels>, Box<AuthFailure>> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(team_id.map(str::to_owned));
        Ok(self
            .answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or(None))
    }
}

#[derive(Default)]
pub(crate) struct ZeroCostFake {
    pub(crate) zero: bool,
}

impl ZeroCostProbe for ZeroCostFake {
    fn is_zero(&self, _model: &RequestedModels) -> bool {
        self.zero
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecordedQuery {
    pub(crate) counter_key: String,
    pub(crate) fallback_spend: Decimal,
    pub(crate) max_budget: Option<Decimal>,
    pub(crate) fallback_authoritative: bool,
}

fn snapshot(query: &SpendQuery<'_>) -> RecordedQuery {
    RecordedQuery {
        counter_key: query.counter_key.to_owned(),
        fallback_spend: query.fallback_spend,
        max_budget: query.max_budget,
        fallback_authoritative: query.fallback_authoritative,
    }
}

#[derive(Default)]
pub(crate) struct SpendFake {
    spends: Mutex<VecDeque<Result<Decimal, SpendReadError>>>,
    pub(crate) queries: Mutex<Vec<RecordedQuery>>,
    pub(crate) log: EventLog,
}

impl SpendFake {
    pub(crate) fn script(&self, spend: Decimal) {
        self.spends.lock().unwrap().push_back(Ok(spend));
    }

    pub(crate) fn script_error(&self, error: SpendReadError) {
        self.spends.lock().unwrap().push_back(Err(error));
    }

    pub(crate) fn queries(&self) -> Vec<RecordedQuery> {
        self.queries.lock().unwrap().clone()
    }
}

#[async_trait]
impl SpendReader for SpendFake {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        self.queries.lock().unwrap().push(snapshot(query));
        self.log.push("spend");
        self.spends
            .lock()
            .unwrap()
            .pop_front()
            .expect("the spend reader ran out of scripted spends")
    }
}

#[derive(Default)]
pub(crate) struct MembersFake {
    pub(crate) cached_answers: Mutex<VecDeque<Result<Option<LiteLLMTeamMembership>, AuthFailure>>>,
    pub(crate) found: Mutex<Option<LiteLLMTeamMembership>>,
    pub(crate) cached_calls: Mutex<Vec<(String, String)>>,
    pub(crate) find_calls: Mutex<Vec<(String, String)>>,
    pub(crate) remembers: Mutex<Vec<f64>>,
    pub(crate) find_failure: Mutex<Option<String>>,
    pub(crate) remember_failure: Mutex<Option<String>>,
}

fn named_failure(message: Option<String>) -> Result<(), Box<AuthFailure>> {
    message.map_or(Ok(()), |detail| {
        Err(Box::new(AuthFailure::Other {
            message: detail,
            param: None,
        }))
    })
}

type MemberAnswer = Result<Option<LiteLLMTeamMembership>, AuthFailure>;

fn note(calls: &Mutex<Vec<(String, String)>>, user_id: &str, team_id: &str) {
    calls
        .lock()
        .unwrap()
        .push((user_id.to_owned(), team_id.to_owned()));
}

#[async_trait]
impl MemberSource for MembersFake {
    async fn cached(&self, user_id: &str, team_id: &str) -> MemberAnswer {
        note(&self.cached_calls, user_id, team_id);
        self.cached_answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(None))
    }

    async fn find(&self, user_id: &str, team_id: &str) -> MemberAnswer {
        note(&self.find_calls, user_id, team_id);
        named_failure(self.find_failure.lock().unwrap().take()).map_err(|failure| *failure)?;
        Ok(self.found.lock().unwrap().clone())
    }

    async fn remember(
        &self,
        _user_id: &str,
        _team_id: &str,
        _member: &LiteLLMTeamMembership,
        ttl: f64,
    ) -> Result<(), AuthFailure> {
        self.remembers.lock().unwrap().push(ttl);
        let failure = self.remember_failure.lock().unwrap().take();
        if let Some(message) = failure {
            return Err(AuthFailure::Other {
                message,
                param: None,
            });
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct AlertsFake {
    pub(crate) alerts: Mutex<Vec<BudgetAlert>>,
    pub(crate) log: EventLog,
}

impl AlertsFake {
    pub(crate) fn take(&self) -> Vec<BudgetAlert> {
        mem::take(&mut *self.alerts.lock().unwrap())
    }
}

impl AlertSink for AlertsFake {
    fn schedule(&self, alert: BudgetAlert) {
        self.log.push("alert");
        self.alerts.lock().unwrap().push(alert);
    }
}

#[derive(Default)]
pub(crate) struct ModelLimiterFake {
    pub(crate) answer: bool,
    pub(crate) failure: Mutex<Option<ErrorClass>>,
    pub(crate) calls: Mutex<Vec<(String, String)>>,
    scripted: Mutex<VecDeque<Result<bool, ErrorClass>>>,
}

impl ModelLimiterFake {
    pub(crate) fn script(&self, answer: Result<bool, ErrorClass>) {
        self.scripted.lock().unwrap().push_back(answer);
    }

    fn check(&self, id: &str, model: &str) -> Result<bool, ErrorClass> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((id.to_owned(), model.to_owned()));
        let next = self
            .scripted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        if let Some(scripted) = next {
            return scripted;
        }
        let failure = self
            .failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        failure.map_or(Ok(self.answer), Err)
    }
}

#[async_trait]
impl UserModelBudgetLimiter for ModelLimiterFake {
    async fn is_user_within_model_budget(
        &self,
        user_id: &str,
        _budget: &BTreeMap<String, JsonData>,
        model: &str,
    ) -> Result<bool, ErrorClass> {
        self.check(user_id, model)
    }
}

#[async_trait]
impl EndUserModelBudgetLimiter for ModelLimiterFake {
    async fn is_end_user_within_model_budget(
        &self,
        end_user_id: &str,
        _budget: &BTreeMap<String, JsonData>,
        model: &str,
    ) -> Result<bool, ErrorClass> {
        self.check(end_user_id, model)
    }
}

#[derive(Default)]
pub(crate) struct KeyBudgetFake {
    pub(crate) calls: Mutex<Vec<String>>,
    failures: Mutex<VecDeque<String>>,
}

impl KeyBudgetFake {
    pub(crate) fn fail(&self, message: &str) {
        self.failures.lock().unwrap().push_back(message.to_owned());
    }
}

#[async_trait]
impl KeyBudgetFallback for KeyBudgetFake {
    async fn check(
        &self,
        _token: &UserAPIKeyAuth,
        model: &str,
        _request_data: &mut JsonObject,
        _route: &str,
    ) -> Result<(), AuthFailure> {
        self.calls.lock().unwrap().push(model.to_owned());
        let failure = self.failures.lock().unwrap().pop_front();
        named_failure(failure).map_err(|error| *error)
    }
}

pub(crate) enum TeamScript {
    Found(Box<TeamSnapshot>),
    HttpFailure,
    Failure(String),
}

#[derive(Default)]
pub(crate) struct TeamsFake {
    script: Mutex<Option<TeamScript>>,
    pub(crate) calls: Mutex<Vec<String>>,
}

impl TeamsFake {
    pub(crate) fn script(&self, script: TeamScript) {
        *self.script.lock().unwrap() = Some(script);
    }
}

#[async_trait]
impl TeamSource for TeamsFake {
    async fn get(&self, team_id: &str) -> Result<TeamLookup, AuthFailure> {
        self.calls.lock().unwrap().push(team_id.to_owned());
        let scripted = self
            .script
            .lock()
            .unwrap()
            .take()
            .unwrap_or(TeamScript::HttpFailure);
        match scripted {
            TeamScript::Found(snapshot) => Ok(TeamLookup::Found(snapshot)),
            TeamScript::HttpFailure => Ok(TeamLookup::HttpFailure),
            TeamScript::Failure(message) => Err(AuthFailure::Other {
                message,
                param: None,
            }),
        }
    }
}

#[derive(Default)]
pub(crate) struct PermissionsFake {
    pub(crate) answer: Mutex<Option<LiteLLMObjectPermissionTable>>,
    pub(crate) calls: Mutex<Vec<Option<String>>>,
}

#[async_trait]
impl Permissions for PermissionsFake {
    async fn resolve(
        &self,
        object_permission_id: Option<&str>,
    ) -> Result<Option<LiteLLMObjectPermissionTable>, AuthFailure> {
        self.calls
            .lock()
            .unwrap()
            .push(object_permission_id.map(str::to_owned));
        Ok(self.answer.lock().unwrap().clone())
    }
}

#[derive(Default)]
pub(crate) struct ProjectsFake {
    pub(crate) answer: Mutex<Option<ProjectSnapshot>>,
    pub(crate) calls: Mutex<Vec<String>>,
}

#[async_trait]
impl ProjectSource for ProjectsFake {
    async fn get(&self, project_id: &str) -> Result<Option<ProjectSnapshot>, AuthFailure> {
        self.calls.lock().unwrap().push(project_id.to_owned());
        Ok(self.answer.lock().unwrap().take())
    }
}

#[derive(Default)]
pub(crate) struct GlobalSpendFake {
    pub(crate) spend: Mutex<Option<Decimal>>,
    pub(crate) calls: Mutex<usize>,
}

#[async_trait]
impl GlobalSpend for GlobalSpendFake {
    async fn current_spend(&self) -> Result<Option<Decimal>, AuthFailure> {
        {
            let mut calls = self.calls.lock().unwrap();
            *calls = calls.saturating_add(1)
        };
        Ok(*self.spend.lock().unwrap())
    }
}

#[derive(Default)]
pub(crate) struct ProxyAlertsFake {
    pub(crate) events: Mutex<Vec<ProxyBudgetEvent>>,
}

impl ProxyAlerts for ProxyAlertsFake {
    fn schedule(&self, event: ProxyBudgetEvent) {
        self.events.lock().unwrap().push(event);
    }
}

#[derive(Default)]
pub(crate) struct ServiceFake {
    pub(crate) events: Mutex<Vec<AuthServiceEvent>>,
}

impl AuthServiceSink for ServiceFake {
    fn emit(&self, event: &AuthServiceEvent) {
        self.events.lock().unwrap().push(event.clone());
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct NamedFailure(pub(crate) String);

#[derive(Default)]
pub(crate) struct FakeStore {
    pub(crate) by_id: Mutex<Option<JsonData>>,
    pub(crate) failures: Mutex<BTreeMap<&'static str, String>>,
    pub(crate) find_calls: Mutex<Vec<(String, bool)>>,
    pub(crate) create_calls: Mutex<usize>,
    pub(crate) log: EventLog,
}

#[async_trait]
impl UserStore for FakeStore {
    async fn find_by_id(
        &self,
        user_id: &str,
        use_writer: bool,
    ) -> Result<Option<JsonData>, UserStoreError> {
        self.find_calls
            .lock()
            .unwrap()
            .push((user_id.to_owned(), use_writer));
        self.log.push("user");
        let failure = self.failures.lock().unwrap().remove("find_by_id");
        if let Some(message) = failure {
            return Err(UserStoreError::Other(Box::new(NamedFailure(message))));
        }
        Ok(self.by_id.lock().unwrap().clone())
    }

    async fn find_by_sso_id(&self, _sso_user_id: &str) -> Result<Option<JsonData>, UserStoreError> {
        Ok(None)
    }

    async fn find_by_email(&self, _email: &str) -> Result<Option<JsonData>, UserStoreError> {
        Ok(None)
    }

    async fn create(&self, _data: UserCreateData) -> Result<JsonData, UserStoreError> {
        {
            let mut calls = self.create_calls.lock().unwrap();
            *calls = calls.saturating_add(1)
        };
        Err(UserStoreError::Other(Box::new(NamedFailure(
            "create must not run for a resolving lookup".to_owned(),
        ))))
    }

    async fn update_sso_user_id(
        &self,
        _user_id: &str,
        _sso_user_id: &str,
    ) -> Result<(), UserStoreError> {
        Ok(())
    }

    async fn backfill_null_email(
        &self,
        _user_id: &str,
        _email: &str,
    ) -> Result<(), UserStoreError> {
        Ok(())
    }

    async fn reread_for_backfill(
        &self,
        _user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, UserStoreError> {
        Ok(None)
    }
}

pub(crate) struct FakeCache {
    pub(crate) cached: Mutex<Option<LiteLLMUserTable>>,
    pub(crate) writes: Mutex<Vec<(String, f64)>>,
    ttl: f64,
}

impl FakeCache {
    pub(crate) fn new(ttl: f64) -> Self {
        Self {
            cached: Mutex::new(None),
            writes: Mutex::new(Vec::new()),
            ttl,
        }
    }
}

#[async_trait]
impl UserCache for FakeCache {
    async fn read(&self, _key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        Ok(self.cached.lock().unwrap().clone())
    }

    async fn write(
        &self,
        key: &str,
        user: &LiteLLMUserTable,
        ttl: f64,
    ) -> Result<(), UserCacheError> {
        self.writes.lock().unwrap().push((key.to_owned(), ttl));
        *self.cached.lock().unwrap() = Some(user.clone());
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        self.ttl
    }
}

pub(crate) struct FakeReset;

impl BudgetResetCalculator for FakeReset {
    fn reset_time(&self, _budget_duration: &str) -> Result<Timestamp, PortError> {
        serde_json::from_str("\"2026-01-01T00:00:00+00:00\"")
            .map_err(|error| PortError::new(&error.to_string()))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DepsOptions {
    pub(crate) has_database: bool,
    pub(crate) has_router: bool,
}

impl Default for DepsOptions {
    fn default() -> Self {
        Self {
            has_database: true,
            has_router: false,
        }
    }
}

pub(crate) struct OptionalSources {
    pub(crate) members: Option<MembersFake>,
    pub(crate) alerts: Option<AlertsFake>,
    pub(crate) teams: Option<TeamsFake>,
    pub(crate) permissions: Option<PermissionsFake>,
    pub(crate) projects: Option<ProjectsFake>,
    pub(crate) global_spend: Option<GlobalSpendFake>,
    pub(crate) proxy_alerts: Option<ProxyAlertsFake>,
    pub(crate) lookup: Option<UserLookup>,
}

pub(crate) struct Harness {
    pub(crate) sources: OptionalSources,
    pub(crate) log: EventLog,
    pub(crate) clock: FixedClock,
    pub(crate) durations: FixedDurations,
    pub(crate) access: AccessFake,
    pub(crate) prefetch: PrefetchFake,
    pub(crate) models: ModelsFake,
    pub(crate) zero_cost: ZeroCostFake,
    pub(crate) spend: SpendFake,
    pub(crate) user_model_budget: ModelLimiterFake,
    pub(crate) key_budget: KeyBudgetFake,
    pub(crate) end_user_model_budget: ModelLimiterFake,
    pub(crate) service: ServiceFake,
    pub(crate) store: Arc<FakeStore>,
    pub(crate) cache: Arc<FakeCache>,
    pub(crate) global_max_budget: Decimal,
    pub(crate) throttle_pct: Option<f64>,
}

impl Default for Harness {
    fn default() -> Self {
        Self::new()
    }
}

impl Harness {
    pub(crate) fn new() -> Self {
        let log = EventLog::default();
        let (store, cache) = lookup_ports(&log);
        Self {
            sources: optional_sources(&log, &cache, &store),
            log: log.clone(),
            clock: FixedClock::default(),
            durations: FixedDurations,
            access: AccessFake {
                log: log.clone(),
                failure: Mutex::new(None),
            },
            prefetch: PrefetchFake { log: log.clone() },
            models: ModelsFake::default(),
            zero_cost: ZeroCostFake::default(),
            spend: SpendFake {
                spends: Mutex::new(VecDeque::new()),
                queries: Mutex::new(Vec::new()),
                log: log.clone(),
            },
            user_model_budget: ModelLimiterFake::default(),
            key_budget: KeyBudgetFake::default(),
            end_user_model_budget: ModelLimiterFake::default(),
            service: ServiceFake::default(),
            store,
            cache,
            global_max_budget: Decimal::ZERO,
            throttle_pct: None,
        }
    }

    pub(crate) fn deps(&self, options: DepsOptions) -> Dependencies<'_> {
        let OptionalSources {
            members,
            alerts,
            teams,
            permissions,
            projects,
            global_spend,
            proxy_alerts,
            lookup,
        } = &self.sources;
        Dependencies {
            has_database: options.has_database,
            has_router: options.has_router,
            global_max_budget: self.global_max_budget,
            minimum_custom_key_length: MINIMUM_KEY_LENGTH,
            admin_name: ADMIN_NAME,
            global_alert_emails: None,
            alert_fraction: Money::Finite(dec_text("0.8")),
            throttle_pct: self.throttle_pct,
            clock: &self.clock,
            durations: &self.durations,
            access: Some(&self.access),
            prefetch: &self.prefetch,
            users: lookup.as_ref(),
            models: &self.models,
            zero_cost: &self.zero_cost,
            spend: &self.spend,
            members: members.as_ref().map::<&dyn MemberSource, _>(|dep| dep),
            alerts: alerts.as_ref().map::<&dyn AlertSink, _>(|dep| dep),
            user_model_budget: Some(&self.user_model_budget),
            key_budget: Some(&self.key_budget),
            end_user_model_budget: Some(&self.end_user_model_budget),
            teams: teams.as_ref().map::<&dyn TeamSource, _>(|dep| dep),
            permissions: permissions.as_ref().map::<&dyn Permissions, _>(|dep| dep),
            projects: projects.as_ref().map::<&dyn ProjectSource, _>(|dep| dep),
            global_spend: global_spend.as_ref().map::<&dyn GlobalSpend, _>(|dep| dep),
            proxy_alerts: proxy_alerts.as_ref().map::<&dyn ProxyAlerts, _>(|dep| dep),
            service: &self.service,
        }
    }

    pub(crate) fn set_user(&self, user_id: &str, extra: &str) {
        let record = if extra.is_empty() {
            json(&format!(r#"{{"user_id":"{user_id}"}}"#))
        } else {
            json(&format!(r#"{{"user_id":"{user_id}",{extra}}}"#))
        };
        *self.store.by_id.lock().unwrap() = Some(record);
    }
}

fn user_lookup(cache: &Arc<FakeCache>, store: &Arc<FakeStore>) -> UserLookup {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the built-in patterns compile");
    UserLookup {
        cache: Arc::<FakeCache>::clone(cache),
        store: Some(Arc::<FakeStore>::clone(store)),
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        db_cache_expiry: 5,
        budget_reset: Arc::new(FakeReset),
        enrollment: Arc::new(NoDefaultTeams),
        tasks: TaskTracker::new(),
        defaults: None,
        redactor: Arc::new(redactor),
    }
}

fn lookup_ports(log: &EventLog) -> (Arc<FakeStore>, Arc<FakeCache>) {
    let mut store = FakeStore::default();
    store.log.clone_from(log);
    (Arc::new(store), Arc::new(FakeCache::new(60.0)))
}

fn optional_sources(
    log: &EventLog,
    cache: &Arc<FakeCache>,
    store: &Arc<FakeStore>,
) -> OptionalSources {
    let lookup = user_lookup(cache, store);
    OptionalSources {
        members: Some(MembersFake::default()),
        alerts: Some(AlertsFake {
            alerts: Mutex::new(Vec::new()),
            log: log.clone(),
        }),
        teams: Some(TeamsFake::default()),
        permissions: Some(PermissionsFake::default()),
        projects: Some(ProjectsFake::default()),
        global_spend: Some(GlobalSpendFake::default()),
        proxy_alerts: Some(ProxyAlertsFake::default()),
        lookup: Some(lookup),
    }
}
