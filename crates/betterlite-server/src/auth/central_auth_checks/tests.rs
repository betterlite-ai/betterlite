#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Extension;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroupCeiling;
use betterlite_auth::agent_access_groups::error::AccessGroupsError;
use betterlite_auth::agent_caller::error::AgentCallerError;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::auth_admission::input::{CentralChecksGate as _, CommonChecksRun};
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_cache::payload::PayloadError;
use betterlite_auth::auth_common_checks::context::CatchingTeamOrganization;
use betterlite_auth::auth_model_grants::access_source::AgentAccessSource;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::ports::OrgCache;
use betterlite_auth::auth_prefetch::rows::CachedProject;
use betterlite_auth::budget_admission_handoff::overlay::KeyDefaultBudgetSource;
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_auth::central_auth_checks::fetch::{CentralFetches, SlotFailure, TeamSlotFailure};
use betterlite_auth::central_auth_checks::input::{
    CentralPolicyChecks, CheckSwitch, CommonChecksRequest, CounterBatch, EndUserFetch,
    EndUserIdResolution, PreAuthMetadata, ReservationRequest, SkipBudgetChecks, SkipRequest,
    TeamModelBudgetRequest, UserFetch,
};
use betterlite_auth::organization_route_policy::team_context::add_team_org_context;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::central_auth_checks::Settings;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::database_availability::policy::AllowRequestsOnOutage;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::gate::ProductionGate;
use super::policy::ProductionPolicy;
use super::rule::CentralAuthChecksRule;
use super::stage_input;
use crate::auth::auth_common_checks::rule::CommonChecksRule;
use crate::auth::auth_common_checks::stage_input as common_stage_input;
use crate::auth::auth_identity::{
    AuthBackend, AuthContext, INSTALLED_STAGES, StageInput, dispatch,
};
use crate::auth::auth_tenant_budgets::TenantBudgetRule;
use crate::auth::failures::stage_failure_response;
use crate::auth::model_grant_intersection::GrantRule;
use crate::auth::prefetch_stage;
use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::routes;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::virtual_key_auth::authorize;

// a recognized route, so the auth chain runs before the marking handler
const MODEL_ROUTE: &str = "/v1/files";
const CHAT_ROUTE: &str = "/v1/chat/completions";
const MASTER_KEY: &str = "secret-master-key";
const PLAIN_KEY: &str = r#"{"user_id":"user-1","api_key":"sk-plain"}"#;

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .expect("the test config loads")
}

fn master_context(master_key: &SecretString) -> AuthContext {
    let input = StageInput::MasterKey(Some(master_key.clone()));
    let Ok(context) = dispatch(AuthBackend::MasterKey, &input, master_key) else {
        panic!("the master key stage authenticates");
    };
    context
}

fn key() -> UserAPIKeyAuth {
    let JsonData::Object(fields) =
        serde_json::from_str(PLAIN_KEY).expect("the key fixture decodes")
    else {
        panic!("the key fixture is an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key fixture constructs")
}

fn proxy_exception(message: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: "auth_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(401),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

struct NoFetches;

#[async_trait]
impl CentralFetches for NoFetches {
    async fn team(
        &self,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamSlotFailure> {
        Ok(None)
    }

    async fn user(&self, _request: UserFetch<'_>) -> Result<Option<LiteLLMUserTable>, SlotFailure> {
        Ok(None)
    }

    async fn project(&self, _project_id: &str) -> Result<Option<CachedProject>, SlotFailure> {
        Ok(None)
    }

    async fn end_user(
        &self,
        _request: EndUserFetch<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, SlotFailure> {
        Ok(None)
    }

    async fn global_spend(&self, _token: &str) -> Result<Option<Decimal>, SlotFailure> {
        Ok(None)
    }
}

struct EndUsers;

#[async_trait]
impl EndUserIdResolution for EndUsers {
    fn raw_id(&self, _body: &JsonObject, _headers: &HeaderMap) -> Option<String> {
        None
    }

    async fn resolve(
        &self,
        _raw: Option<&str>,
        _key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<String>, CentralChecksError> {
        Ok(None)
    }
}

struct NoOrg;

type CacheResult = Result<(), AuthCacheError>;

#[async_trait]
impl OrgCache for NoOrg {
    async fn read_org(
        &self,
        _key: &str,
        _local_only: bool,
    ) -> Result<Option<OrganizationTable>, AuthCacheError> {
        Ok(None)
    }

    async fn write_org(&self, _key: &str, _org: &OrganizationTable, _ttl: f64) -> CacheResult {
        Ok(())
    }

    async fn read_project(&self, _key: &str) -> Result<Option<CachedProject>, AuthCacheError> {
        Ok(None)
    }

    async fn write_project(&self, _key: &str, _project: &CachedProject, _ttl: f64) -> CacheResult {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        0.0
    }
}

struct NoBudget;

#[async_trait]
impl KeyDefaultBudgetSource for NoBudget {
    async fn key_default_budget(
        &self,
        _key_end_user_budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, PayloadError> {
        Ok(None)
    }
}

// the checked block the stage runs: the policy answers the failure a case installs
struct Policy {
    failure: Option<ProxyException>,
    runs: AtomicUsize,
}

impl Policy {
    fn passing() -> Self {
        Self {
            failure: None,
            runs: AtomicUsize::new(0),
        }
    }

    fn failing(failure: ProxyException) -> Self {
        Self {
            failure: Some(failure),
            runs: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl CentralPolicyChecks for Policy {
    async fn common_checks(
        &self,
        request: CommonChecksRequest<'_>,
    ) -> Result<UserAPIKeyAuth, CentralChecksError> {
        self.runs.fetch_add(1, Ordering::AcqRel);
        if let Some(failure) = &self.failure {
            return Err(CentralChecksError::Proxy(Box::new(failure.clone())));
        }
        Ok(request.token)
    }

    async fn team_model_budget(
        &self,
        _request: TeamModelBudgetRequest<'_>,
    ) -> Result<(), CentralChecksError> {
        Ok(())
    }

    async fn reservation(
        &self,
        request: ReservationRequest<'_>,
    ) -> Result<UserAPIKeyAuth, CentralChecksError> {
        Ok(request.token)
    }
}

struct Metadata;

impl PreAuthMetadata for Metadata {
    fn pre_seed(&self, _body: &mut JsonObject, _route: &str) {}

    fn apply_header_tags(&self, _body: &mut JsonObject, _headers: &HeaderMap) {}
}

struct Counters;

impl CounterBatch for Counters {
    fn bind(&self, _token: &UserAPIKeyAuth, _end_user_id: Option<&str>) {}

    fn release(&self) {}
}

struct Skip;

impl SkipBudgetChecks for Skip {
    fn skip(&self, _request: &SkipRequest<'_>) -> Result<bool, CentralChecksError> {
        Ok(false)
    }
}

fn rule(policy: Arc<Policy>) -> Arc<CentralAuthChecksRule> {
    Arc::new(CentralAuthChecksRule {
        auth: key(),
        force_virtual_key_checks: CheckSwitch(false),
        custom_auth_configured: CheckSwitch(false),
        no_auth_dev_mode: CheckSwitch(false),
        additional_public_route: CheckSwitch(false),
        fetches: Arc::new(NoFetches),
        end_users: Arc::new(EndUsers),
        org: Arc::new(OrgLookup {
            store: None,
            cache: Arc::new(NoOrg),
            in_memory_ttl: 0.0,
        }),
        outage: AllowRequestsOnOutage::default(),
        default_budget: Arc::new(NoBudget),
        policy,
        metadata: Arc::new(Metadata),
        counters: Arc::new(Counters),
        skip: Arc::new(Skip),
        applied: Mutex::new(None),
    })
}

fn applied(rule: &CentralAuthChecksRule) -> Option<UserAPIKeyAuth> {
    rule.applied
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

#[tokio::test]
async fn stage_is_registered() {
    assert!(INSTALLED_STAGES.contains(&AuthBackend::CentralAuthChecks));

    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let config = config();
    let state = state_for(&config);
    let policy = Arc::new(Policy::passing());
    let injected = rule(Arc::clone(&policy));
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(&injected));
    request.extensions_mut().insert(state);
    let body = Bytes::from_static(br#"{"model":"gpt-4"}"#);
    let Ok(staged) = stage_input(&request, Some(&context), Some(&body)) else {
        panic!("the B732 constructor builds the common-check stage input");
    };
    let Ok(StageInput::CentralAuthChecks(checks)) = prefetch_stage(staged).await else {
        panic!("the installed common-check stage forwards the request");
    };
    let Ok(forwarded) = dispatch(
        AuthBackend::CentralAuthChecks,
        &StageInput::CentralAuthChecks(checks),
        &master_key,
    ) else {
        panic!("the B732 constructor dispatches to the production common-check stage");
    };
    assert_eq!(forwarded.principal.subject, "master_key");
    assert_eq!(
        policy.runs.load(Ordering::Acquire),
        1,
        "the stage runs the common checks exactly once"
    );
    assert!(
        applied(&injected).is_some(),
        "the stage keeps the token the checks produced"
    );
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

fn application(config: &Config, rule: Arc<CentralAuthChecksRule>) -> Router {
    routes::tests::router(
        state_for(config),
        Router::new().route(MODEL_ROUTE, post(mark_called)),
        Router::new(),
    )
    .layer(Extension(rule))
}

fn request_to(reached: &Arc<AtomicBool>) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(MODEL_ROUTE)
        .header(header::AUTHORIZATION, "Bearer secret-master-key")
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(reached));
    request
}

#[tokio::test]
async fn failure_stops_downstream() {
    let reached = Arc::new(AtomicBool::new(false));
    let policy = Arc::new(Policy::failing(proxy_exception(
        "the centralized checks rejected this key",
    )));
    let response = application(&config(), rule(policy))
        .oneshot(request_to(&reached))
        .await
        .expect("the request reaches the router");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
    assert!(
        text.contains("the centralized checks rejected this key"),
        "{text}"
    );
    assert!(text.contains("\"type\":\"auth_error\""), "{text}");
    assert!(text.contains("\"code\":\"401\""), "{text}");
    assert!(!reached.load(Ordering::Acquire));
}

// the production gate forwards the policy's answer over the facts it builds, never a placeholder success
#[tokio::test]
async fn production_gate_runs_the_checks() {
    let policy = Arc::new(Policy::failing(proxy_exception(
        "the centralized checks rejected this key",
    )));
    let gate = ProductionGate {
        rule: rule(Arc::clone(&policy)),
        settings: Arc::new(Settings::default()),
        database: false,
    };
    let mut auth = key();
    let mut body: JsonObject =
        serde_json::from_str(r#"{"model":"gpt-4"}"#).expect("a request body");
    let headers = HeaderMap::new();
    let query = JsonObject::new();
    let checks_run = CommonChecksRun {
        token: &mut auth,
        route: MODEL_ROUTE,
        method: Some("POST"),
        headers: &headers,
        query: &query,
        body: &mut body,
        force_virtual_key_checks: false,
    };
    let Err(error) = gate.run(checks_run).await else {
        panic!("the gate forwards the policy failure");
    };
    assert_eq!(policy.runs.load(Ordering::Acquire), 1_usize);
    let CentralChecksError::Proxy(exception) = error else {
        panic!("the failing policy keeps its exception");
    };
    assert_eq!(
        exception.message,
        "the centralized checks rejected this key"
    );
}

#[test]
fn debug_lists_the_rule_fields() {
    let rendered = format!("{:?}", rule(Arc::new(Policy::passing())));
    assert!(rendered.contains("custom_auth_configured"), "{rendered}");
    assert!(rendered.contains("no_auth_dev_mode"), "{rendered}");
}

#[rstest::rstest]
#[case::ordinary(false, StatusCode::OK, 1_usize)]
#[case::forced(true, StatusCode::UNAUTHORIZED, 0_usize)]
#[tokio::test]
async fn forced_rule_keeps_route_policy(
    #[case] forced: bool,
    #[case] expected: StatusCode,
    #[case] runs: usize,
) {
    let settings = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let state = state_for(&settings);
    let policy = Arc::new(Policy::passing());
    let mut injected = rule(Arc::clone(&policy));
    Arc::get_mut(&mut injected)
        .unwrap()
        .force_virtual_key_checks = CheckSwitch(forced);
    let mut request = Request::get("/global/spend/reset")
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(injected);
    request.extensions_mut().insert(Arc::clone(&state));
    let result = Box::pin(authorize(state, None, request, stage_failure_response)).await;
    let status = match result {
        Ok(_) => StatusCode::OK,
        Err(denied) => denied.response.status(),
    };
    assert_eq!(status, expected);
    assert_eq!(policy.runs.load(Ordering::Acquire), runs);
}

// B8646 fills the agent-access slot; the rule must carry whatever source the state already holds
struct NoAgentAccess;

#[async_trait]
impl AgentAccessSource for NoAgentAccess {
    fn managed_policy(&self, _auth: Option<&UserAPIKeyAuth>) -> Option<AgentResponse> {
        None
    }

    async fn managed_ceilings(
        &self,
        _policy: &AgentResponse,
    ) -> Result<Vec<AgentAccessGroupCeiling>, AccessGroupsError> {
        Ok(Vec::new())
    }

    async fn unmanaged_ceiling(
        &self,
        _agent_id: &str,
    ) -> Result<Option<AgentAccessGroupCeiling>, AccessGroupsError> {
        Ok(None)
    }

    async fn caller_auth(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<UserAPIKeyAuth>, AgentCallerError> {
        Ok(None)
    }

    async fn caller_team(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, AgentCallerError> {
        Ok(None)
    }

    async fn caller_user(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<LiteLLMUserTable>, AgentCallerError> {
        Ok(None)
    }
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["central-auth-checks-policy-tests"])
        .url
        .map(SecretString::from);
    let statements =
        catalog_statements(&PACKAGED_CATALOGS).expect("the packaged catalogs provide statements");
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("a Postgres database fixture");
    let manager = Manager::new(
        fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses"),
        NoTls,
    );
    let pool = Pool::builder(manager)
        .max_size(1)
        .build()
        .expect("the fixture pool builds");
    (fixture, pool)
}

fn state_with_agent_source(config: &Config) -> Arc<ServerState> {
    let mut state = state_for(config);
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .auth_model_grants
        .source = Some(Arc::new(NoAgentAccess));
    state
}

fn policy_for(state: &Arc<ServerState>, store: &Arc<PostgresStore>) -> ProductionPolicy {
    let request = Request::post(CHAT_ROUTE)
        .body(Body::empty())
        .expect("the request builds");
    let bytes = Bytes::from_static(br#"{"model":"gpt-4"}"#);
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let Ok(StageInput::AuthCommonChecks(common)) =
        common_stage_input(&request, Some(&context), Some(&bytes))
    else {
        panic!("the common-check stage input builds");
    };
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(
            state,
            || Some(RoutedStores::writer_only(Arc::clone(store))),
            &tasks,
        )
        .expect("the shared ports build over the fixture store");
    ProductionPolicy {
        state: Arc::clone(state),
        ports,
        stage: *common,
        release: None,
        counter: None,
    }
}

fn common_request<'request>(
    token: UserAPIKeyAuth,
    body: &'request mut JsonObject,
    headers: &'request HeaderMap,
    query: &'request JsonObject,
) -> CommonChecksRequest<'request> {
    CommonChecksRequest {
        route: CHAT_ROUTE,
        method: Some("POST"),
        headers,
        query,
        body,
        token,
        team: None,
        team_cached: None,
        user: None,
        project: None,
        end_user: None,
        global_spend: None,
        skip_budget_checks: false,
    }
}

async fn seed_team_organization(pool: &Pool) {
    let client = pool.get().await.expect("a fixture connection");
    client
        .batch_execute(
            r#"
        INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "max_budget", "created_by", "updated_by")
            VALUES ('budget-org', 0, 'seed', 'seed');
        INSERT INTO "LiteLLM_OrganizationTable" ("organization_id", "organization_alias", "budget_id", "created_by", "updated_by")
            VALUES ('org-1', 'Org One', 'budget-org', 'seed', 'seed');
        INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "organization_id")
            VALUES ('team-1', 'Team One', 'org-1');
    "#,
        )
        .await
        .expect("the team organization rows insert");
}

// no collaborator the policy port fills may stay at the Default that skips its check
#[tokio::test]
async fn common_rule_fills_every_optional_collaborator() {
    let (fixture, pool) = database().await;
    let store = Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    });
    let state = state_with_agent_source(&config());
    let production = policy_for(&state, &store);
    let mut body: JsonObject =
        serde_json::from_str(r#"{"model":"gpt-4"}"#).expect("a request body");
    let headers = HeaderMap::new();
    let query = JsonObject::new();
    let request = common_request(key(), &mut body, &headers, &query);
    let rule = production.common_rule(&request);
    assert_common_collaborators(&rule);
    assert_team_collaborators(&rule.teams);
    assert_tenant_collaborators(&rule.tenant);
    assert_grant_collaborators(&rule.grant);
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

fn assert_common_collaborators(rule: &CommonChecksRule) {
    assert!(rule.auth.is_some(), "the rule carries the request token");
    assert!(rule.catalog.is_some(), "pricing");
    assert!(rule.view.is_some(), "view");
    assert!(rule.provider.is_some(), "provider");
    assert!(rule.team_lookup.is_some(), "team lookup");
    assert!(rule.agent_access.is_some(), "agent access");
    assert!(rule.user_alerts.is_some(), "user alerts");
    assert!(rule.end_user_budget.is_some(), "end user budget");
    assert!(rule.team_org.is_some(), "team organization");
    assert!(rule.resources.is_some(), "resources");
}

fn assert_team_collaborators(teams: &TeamBudgetRule) {
    assert!(teams.view.is_some(), "team view");
    assert!(teams.provider.is_some(), "team provider");
    assert!(teams.reader.is_some(), "team spend reader");
    assert!(teams.memberships.is_some(), "team memberships");
    assert!(teams.defaults.is_some(), "team defaults");
    assert!(teams.member_alerts.is_some(), "member alerts");
    assert!(teams.team_alerts.is_some(), "team alerts");
    assert!(teams.durations.is_some(), "team durations");
}

fn assert_tenant_collaborators(tenant: &TenantBudgetRule) {
    assert!(tenant.organizations.is_some(), "tenant organizations");
    assert!(tenant.cache.is_some(), "tenant cache");
    assert!(tenant.tags.is_some(), "tag budgets");
    assert!(tenant.groups.is_some(), "access group budgets");
    assert!(tenant.reader.is_some(), "tenant spend reader");
    assert!(tenant.alerts.is_some(), "tenant alerts");
}

fn assert_grant_collaborators(grant: &GrantRule) {
    assert!(
        grant.key.is_some(),
        "the grant walk reads the request token"
    );
    assert!(grant.sources.is_some(), "grant sources");
    assert!(grant.groups.is_some(), "serving groups");
}

// _fetch_team_org_id: the team's organization is added to the body the route gate reads
#[tokio::test]
async fn common_rule_team_organization_reaches_the_route_body() {
    let (fixture, pool) = database().await;
    seed_team_organization(&pool).await;
    let store = Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    });
    let state = state_with_agent_source(&config());
    let production = policy_for(&state, &store);
    let body: JsonObject = serde_json::from_str(r#"{"team_id":"team-1"}"#).expect("a request body");
    let lookup = CatchingTeamOrganization {
        port: production.ports.collaborators.team_org.as_ref(),
    };
    let enriched = add_team_org_context("/team/update", &body, &lookup, None)
        .await
        .expect("the port answers the seeded team");
    assert_eq!(
        enriched.get("organization_id"),
        Some(&Json::Text("org-1".to_owned()))
    );
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}
