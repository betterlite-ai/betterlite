use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::central_auth_checks::Settings as CentralSettings;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::database_availability::policy::AllowRequestsOnOutage;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use http::HeaderMap;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use tokio::sync::Barrier;

use crate::auth_cache::AuthCacheError;
use crate::auth_cache::payload::PayloadError;
use crate::auth_org_lookup::organization::OrgLookup;
use crate::auth_org_lookup::ports::{OrgCache, OrgStore, StoreAnswer};
use crate::auth_prefetch::rows::CachedProject;
use crate::auth_team_lookup::error::{TeamFailure, TeamLookupError};
use crate::budget_admission_handoff::overlay::KeyDefaultBudgetSource;
use crate::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

use super::super::error::CentralChecksError;
use super::super::fetch::{CentralFetches, SlotFailure, TeamSlotFailure};
use super::super::input::{
    CentralChecksDeps, CentralChecksInput, CentralPolicyChecks, CheckSwitch, CommonChecksRequest,
    CounterBatch, EndUserFetch, EndUserIdResolution, PreAuthMetadata, ReservationRequest,
    SkipBudgetChecks, SkipRequest, TeamModelBudgetRequest, UserFetch,
};

static OUTAGE: AllowRequestsOnOutage = AllowRequestsOnOutage::Boolean(false);

type CacheResult = Result<(), AuthCacheError>;

pub(super) enum TeamAnswer {
    Row(LiteLLMTeamTableCachedObj),
    Lookup(TeamLookupError),
}

// Every collaborator of the centralized checks, with one event log so a test can read the whole call order.
pub(super) struct World {
    events: Mutex<Vec<String>>,
    team: Mutex<Option<TeamAnswer>>,
    raised: Mutex<BTreeMap<&'static str, ProxyException>>,
    user: Mutex<Option<LiteLLMUserTable>>,
    project: Mutex<Option<CachedProject>>,
    end_user: Mutex<Option<LiteLLMEndUserTable>>,
    global_spend: Mutex<Option<Decimal>>,
    raw: Mutex<Option<String>>,
    resolved: Mutex<Option<String>>,
    skip: AtomicBool,
    fail: Mutex<Option<&'static str>>,
    barrier: Mutex<Option<Arc<Barrier>>>,
    spend_token: Mutex<Option<String>>,
    budget: Mutex<Option<LiteLLMBudgetTable>>,
    budget_calls: AtomicUsize,
    org_row: Mutex<Option<OrganizationTable>>,
    org_write_fails: AtomicBool,
}

impl Default for World {
    fn default() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            team: Mutex::new(None),
            raised: Mutex::new(BTreeMap::new()),
            user: Mutex::new(None),
            project: Mutex::new(None),
            end_user: Mutex::new(None),
            global_spend: Mutex::new(None),
            raw: Mutex::new(None),
            resolved: Mutex::new(None),
            skip: AtomicBool::new(false),
            fail: Mutex::new(None),
            barrier: Mutex::new(None),
            spend_token: Mutex::new(None),
            budget: Mutex::new(None),
            budget_calls: AtomicUsize::new(0),
            org_row: Mutex::new(None),
            org_write_fails: AtomicBool::new(false),
        }
    }
}

impl World {
    pub(super) fn record(&self, event: String) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }

    pub(super) fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.events.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(super) fn set_team(&self, answer: TeamAnswer) {
        *self.team.lock().unwrap_or_else(PoisonError::into_inner) = Some(answer);
    }

    pub(super) fn raise(&self, label: &'static str, exception: ProxyException) {
        self.raised
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(label, exception);
    }

    pub(super) fn set_raw(&self, raw: Option<&str>) {
        *self.raw.lock().unwrap_or_else(PoisonError::into_inner) = raw.map(str::to_owned);
    }

    pub(super) fn set_resolved(&self, resolved: Option<&str>) {
        *self.resolved.lock().unwrap_or_else(PoisonError::into_inner) = resolved.map(str::to_owned);
    }

    pub(super) fn set_user(&self, user: LiteLLMUserTable) {
        *self.user.lock().unwrap_or_else(PoisonError::into_inner) = Some(user);
    }

    pub(super) fn set_project(&self, project: CachedProject) {
        *self.project.lock().unwrap_or_else(PoisonError::into_inner) = Some(project);
    }

    pub(super) fn set_end_user(&self, end_user: LiteLLMEndUserTable) {
        *self.end_user.lock().unwrap_or_else(PoisonError::into_inner) = Some(end_user);
    }

    pub(super) fn set_global_spend(&self, spend: Decimal) {
        *self
            .global_spend
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(spend);
    }

    pub(super) fn set_budget(&self, budget: LiteLLMBudgetTable) {
        *self.budget.lock().unwrap_or_else(PoisonError::into_inner) = Some(budget);
    }

    pub(super) fn set_org_row(&self, org: OrganizationTable) {
        *self.org_row.lock().unwrap_or_else(PoisonError::into_inner) = Some(org);
    }

    pub(super) fn fail_org_write(&self) {
        self.org_write_fails.store(true, Ordering::Release);
    }

    pub(super) fn set_barrier(&self, count: usize) {
        *self.barrier.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(Arc::new(Barrier::new(count)));
    }

    pub(super) fn set_skip(&self, skip: bool) {
        self.skip.store(skip, Ordering::Release);
    }

    pub(super) fn fail_with(&self, stage: &'static str) {
        *self.fail.lock().unwrap_or_else(PoisonError::into_inner) = Some(stage);
    }

    pub(super) fn spend_token(&self) -> Option<String> {
        self.spend_token
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn budget_calls(&self) -> usize {
        self.budget_calls.load(Ordering::Acquire)
    }

    fn failing(&self, stage: &str) -> bool {
        *self.fail.lock().unwrap_or_else(PoisonError::into_inner) == Some(stage)
    }

    fn take_raised(&self, label: &'static str) -> Option<ProxyException> {
        self.raised
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(label)
    }

    fn raised(&self, label: &'static str) -> Result<(), SlotFailure> {
        match self.take_raised(label) {
            Some(exception) => Err(SlotFailure::Raised(Box::new(exception))),
            None => Ok(()),
        }
    }

    fn cached<T>(&self, slot: &Mutex<Option<T>>) -> Option<T>
    where
        T: Clone,
    {
        slot.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    async fn slot<T>(
        &self,
        label: &'static str,
        slot: &Mutex<Option<T>>,
    ) -> Result<Option<T>, SlotFailure>
    where
        T: Clone,
    {
        self.wait().await;
        self.raised(label)?;
        Ok(self.cached(slot))
    }

    async fn wait(&self) {
        let barrier = self
            .barrier
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(barrier) = barrier {
            barrier.wait().await;
        }
    }
}

#[async_trait]
impl CentralFetches for World {
    async fn team(
        &self,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamSlotFailure> {
        self.record("fetch:team".to_owned());
        self.wait().await;
        if let Some(exception) = self.take_raised("team") {
            return Err(TeamSlotFailure::Raised(Box::new(exception)));
        }
        match self
            .team
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            None => Ok(None),
            Some(TeamAnswer::Row(row)) => Ok(Some(row)),
            Some(TeamAnswer::Lookup(error)) => Err(TeamSlotFailure::Lookup(Box::new(error))),
        }
    }

    async fn user(&self, request: UserFetch<'_>) -> Result<Option<LiteLLMUserTable>, SlotFailure> {
        self.record(format!(
            "fetch:user:{}:upsert={}",
            request.user_id, request.upsert
        ));
        self.slot("user", &self.user).await
    }

    async fn project(&self, project_id: &str) -> Result<Option<CachedProject>, SlotFailure> {
        self.record(format!("fetch:project:{project_id}"));
        self.slot("project", &self.project).await
    }

    async fn end_user(
        &self,
        request: EndUserFetch<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, SlotFailure> {
        self.record(format!("fetch:end_user:{}", request.end_user_id));
        self.slot("end_user", &self.end_user).await
    }

    async fn global_spend(&self, token: &str) -> Result<Option<Decimal>, SlotFailure> {
        self.record("fetch:global_spend".to_owned());
        *self
            .spend_token
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(token.to_owned());
        self.slot("global_spend", &self.global_spend).await
    }
}

#[async_trait]
impl CentralPolicyChecks for World {
    async fn common_checks(
        &self,
        request: CommonChecksRequest<'_>,
    ) -> Result<UserAPIKeyAuth, CentralChecksError> {
        self.record(format!(
            "common_checks:team={}:team_blocked={}:user={}:user_id={:?}:user_role={:?}:user_spend={:?}:project={}:end_user={}:end_user_row={:?}:global_spend={:?}:skip={}:tags={}",
            request.team.is_some(),
            request.team.is_some_and(|team| team.fields.base.blocked),
            request.user.is_some(),
            request.user.map(|user| user.user_id.clone()),
            request.user.map(|user| user.user_role.clone()),
            request.user.map(|user| user.spend),
            request.project.is_some(),
            request.end_user.is_some(),
            request.end_user.map(|end_user| end_user.user_id.clone()),
            request.global_spend,
            request.skip_budget_checks,
            request.body.contains_key("client_tags"),
        ));
        if self.failing("common_checks") {
            return Err(CentralChecksError::other("common checks failed".to_owned()));
        }
        Ok(request.token)
    }

    async fn team_model_budget(
        &self,
        _request: TeamModelBudgetRequest<'_>,
    ) -> Result<(), CentralChecksError> {
        self.record("team_model_budget".to_owned());
        if self.failing("team_model_budget") {
            return Err(CentralChecksError::other("team budget failed".to_owned()));
        }
        Ok(())
    }

    async fn reservation(
        &self,
        request: ReservationRequest<'_>,
    ) -> Result<UserAPIKeyAuth, CentralChecksError> {
        self.record(format!(
            "reservation:skip={}:end_user_id={:?}",
            request.skip_budget_checks, request.end_user_id
        ));
        Ok(request.token)
    }
}

impl SkipBudgetChecks for World {
    fn skip(&self, _request: &SkipRequest<'_>) -> Result<bool, CentralChecksError> {
        self.record("skip".to_owned());
        Ok(self.skip.load(Ordering::Acquire))
    }
}

impl PreAuthMetadata for World {
    fn pre_seed(&self, body: &mut JsonObject, route: &str) {
        self.record(format!("pre_seed:{route}"));
        body.insert("litellm_metadata".to_owned(), Json::Object(IndexMap::new()));
    }

    fn apply_header_tags(&self, body: &mut JsonObject, _headers: &HeaderMap) {
        self.record("header_tags".to_owned());
        body.insert("client_tags".to_owned(), Json::List(Vec::new()));
    }
}

impl CounterBatch for World {
    fn bind(&self, _token: &UserAPIKeyAuth, end_user_id: Option<&str>) {
        self.record(format!("bind:end_user_id={end_user_id:?}"));
    }

    fn release(&self) {
        self.record("release".to_owned());
    }
}

#[async_trait]
impl EndUserIdResolution for World {
    fn raw_id(&self, _body: &JsonObject, _headers: &HeaderMap) -> Option<String> {
        self.record("raw".to_owned());
        self.raw
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn resolve(
        &self,
        raw: Option<&str>,
        key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<String>, CentralChecksError> {
        self.record(format!(
            "resolve:raw={raw:?}:budget={key_end_user_budget_id:?}"
        ));
        Ok(self
            .resolved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }
}

#[async_trait]
impl KeyDefaultBudgetSource for World {
    async fn key_default_budget(
        &self,
        _key_end_user_budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, PayloadError> {
        self.budget_calls.fetch_add(1, Ordering::AcqRel);
        Ok(self
            .budget
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }
}

#[async_trait]
impl OrgCache for World {
    async fn read_org(
        &self,
        key: &str,
        _local_only: bool,
    ) -> Result<Option<OrganizationTable>, AuthCacheError> {
        if key.contains("last_known") {
            return Ok(None);
        }
        Ok(self
            .org_row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    async fn write_org(
        &self,
        _key: &str,
        _org: &OrganizationTable,
        _ttl: f64,
    ) -> Result<(), AuthCacheError> {
        if self.org_write_fails.load(Ordering::Acquire) {
            return Err(cache_error());
        }
        Ok(())
    }

    async fn read_project(&self, _key: &str) -> Result<Option<CachedProject>, AuthCacheError> {
        Ok(None)
    }

    async fn write_project(&self, _key: &str, _project: &CachedProject, _ttl: f64) -> CacheResult {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        60.0_f64
    }
}

struct NoStore;

#[async_trait]
impl OrgStore for NoStore {
    async fn find_org(&self, _org_id: &str, _include_budget: bool) -> StoreAnswer<Option<String>> {
        Ok(None)
    }

    async fn find_by_alias(&self, _org_alias: &str) -> StoreAnswer<Vec<String>> {
        Ok(Vec::new())
    }

    async fn find_project(&self, _project_id: &str) -> StoreAnswer<Option<String>> {
        Ok(None)
    }
}

fn cache_error() -> AuthCacheError {
    AuthCacheError::Payload(Box::new(PayloadError::Json(
        serde_json::from_str::<u8>("not an integer").expect_err("the fixture is not an integer"),
    )))
}

pub(super) fn key(text: &str) -> UserAPIKeyAuth {
    let JsonData::Object(fields) = serde_json::from_str(text).expect("the key fixture decodes")
    else {
        panic!("the key fixture is an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key fixture constructs")
}

pub(super) fn user(text: &str) -> LiteLLMUserTable {
    serde_json::from_str(text).expect("the user fixture decodes")
}

pub(super) fn end_user(text: &str) -> LiteLLMEndUserTable {
    serde_json::from_str(text).expect("the end-user fixture decodes")
}

pub(super) fn cached_team(text: &str) -> LiteLLMTeamTableCachedObj {
    serde_json::from_str(text).expect("the cached team fixture decodes")
}

pub(super) fn team(text: &str) -> LiteLLMTeamTable {
    serde_json::from_str(text).expect("the team fixture decodes")
}

pub(super) fn project(text: &str) -> CachedProject {
    serde_json::from_str(text).expect("the project fixture decodes")
}

pub(super) fn organization(text: &str) -> OrganizationTable {
    serde_json::from_str(text).expect("the organization fixture decodes")
}

pub(super) fn proxy(message: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: "proxy_exception".to_owned(),
        param: None,
        code: ExceptionCode::Status(403),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

pub(super) fn missing_team() -> TeamLookupError {
    TeamLookupError::TeamNotFound {
        team_id: "team-1".to_owned(),
    }
}

pub(super) fn unavailable_team() -> TeamLookupError {
    TeamLookupError::TeamUnavailable {
        team_id: "team-1".to_owned(),
        cause: Box::new(TeamFailure::Throttled),
    }
}

// the request facts a case varies; everything else stays at the pinned defaults
pub(super) struct Fixture {
    pub(super) token: UserAPIKeyAuth,
    pub(super) body: JsonObject,
    headers: HeaderMap,
    query: JsonObject,
    pub(super) settings: CentralSettings,
    pub(super) route: String,
    pub(super) force: CheckSwitch,
    pub(super) database: bool,
    pub(super) custom_auth: CheckSwitch,
    pub(super) no_auth: CheckSwitch,
    pub(super) additional_public: CheckSwitch,
}

impl Fixture {
    pub(super) fn new(token: UserAPIKeyAuth) -> Self {
        Self {
            token,
            body: serde_json::from_str(r#"{"model":"gpt-4"}"#).expect("the body fixture decodes"),
            headers: HeaderMap::new(),
            query: JsonObject::new(),
            settings: CentralSettings::default(),
            route: "/v1/chat/completions".to_owned(),
            force: CheckSwitch(false),
            database: true,
            custom_auth: CheckSwitch(false),
            no_auth: CheckSwitch(false),
            additional_public: CheckSwitch(false),
        }
    }

    pub(super) fn input(&mut self) -> CentralChecksInput<'_> {
        CentralChecksInput {
            route: &self.route,
            method: None,
            headers: &self.headers,
            query: &self.query,
            request_data: &mut self.body,
            token: &mut self.token,
            force_virtual_key_checks: self.force,
            settings: &self.settings,
            database: self.database,
            custom_auth_configured: self.custom_auth,
            no_auth_dev_mode: self.no_auth,
            additional_public_route: self.additional_public,
        }
    }
}

pub(super) fn deps<'deps>(world: &'deps World, org: &'deps OrgLookup) -> CentralChecksDeps<'deps> {
    CentralChecksDeps {
        fetches: world,
        end_users: world,
        org,
        outage: &OUTAGE,
        default_budget: world,
        policy: world,
        metadata: world,
        counters: world,
        skip: world,
    }
}

fn org_lookup_with(world: &Arc<World>, store: Option<Arc<dyn OrgStore>>) -> OrgLookup {
    let cache: Arc<dyn OrgCache> = Arc::clone(world);
    OrgLookup {
        store,
        cache,
        in_memory_ttl: 60.0_f64,
    }
}

pub(super) fn org_lookup(world: &Arc<World>) -> OrgLookup {
    org_lookup_with(world, None)
}

pub(super) fn org_lookup_with_store(world: &Arc<World>) -> OrgLookup {
    org_lookup_with(world, Some(Arc::new(NoStore)))
}

pub(super) const PLAIN: &str = r#"{"api_key":"sk-test","team_id":"team-1","user_id":"user-1"}"#;
