#![cfg(test)]

mod object_permissions;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_common_checks::context::{TeamOrganizationFailure, UserBudgetAlert};
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_budgets::money::Money;
use betterlite_auth::auth_key_budgets::spend::SpendReadError;
use betterlite_auth::auth_resource_grants::vector_store::VectorStoreCheckError;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::central_auth_checks::fetch::{SlotFailure, TeamSlotFailure};
use betterlite_auth::central_auth_checks::input::{EndUserFetch, PreAuthMetadata as _, UserFetch};
use betterlite_auth::current_spend::{SpendQuery, WindowDescriptors};
use betterlite_auth::model_budget_limiter::clock::BudgetClock;
use betterlite_auth::model_budget_values::candidates::BedrockCatalog;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_auth::spend_reseed::locks::LockRegistry;
use betterlite_auth::spend_reseed::reseed::SpendCounterReseed;
use betterlite_auth::spend_reseed::rows::{
    SpendAggregateRow, SpendCounterRows, WindowEntity, WindowSpendRow,
};
use betterlite_auth::spend_writes::source::SourceSpendCache;
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_failures::gate::{
    DbLookupStallTracker, LoopBoundSemaphore, SystemClock,
};
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::spend_rows::rows::{
    SpendCounterRows as DbSpendCounterRows, SpendRow as DbSpendRow, SpendRowLookup,
};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_postgres_fixture::connection::PostgresFixture;
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use http::{HeaderMap, HeaderValue};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;

use super::CentralPorts;
use super::collaborators::CheckCollaborators;
use super::fetches::failure;
use crate::auth::auth_common_checks::ports::CoreMetadata;
use crate::budget_services::{BudgetServices, LimiterParts, SettlementParts};
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::tests::router_from_config;
use crate::router_views::RouterViews;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

#[tokio::test]
async fn ports_build_without_a_database_and_answer_no_rows() {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || None, &tasks)
        .expect("the shared ports build without a database");
    let team = ports.fetches.team("team-1").await;
    assert!(matches!(team, Err(TeamSlotFailure::Lookup(_))));
    let user = ports
        .fetches
        .user(UserFetch {
            user_id: "user-1",
            upsert: false,
        })
        .await;
    assert!(matches!(user, Err(SlotFailure::Swallowed(_))));
    let project = ports.fetches.project("project-1").await;
    assert!(matches!(project, Ok(None)));
    let end_user = ports
        .fetches
        .end_user(EndUserFetch {
            end_user_id: "end-user-1",
            token_end_user_max_budget: None,
            key_end_user_budget_id: None,
        })
        .await;
    assert!(matches!(end_user, Ok(None)));
    let spend = ports.fetches.global_spend("sk-token").await;
    assert!(matches!(spend, Ok(None)));
    assert!(ports.team_lookup.database.is_none());
    assert!(ports.member_checks.memberships.is_none());
}

// the production end-user port reads the request's id and, without a database, passes it through
#[tokio::test]
async fn end_user_port_reads_and_passes_the_request_id() {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || None, &tasks)
        .expect("the shared ports build without a database");
    let body: JsonObject =
        serde_json::from_str(r#"{"user": "from-body"}"#).expect("a request body");
    let headers = HeaderMap::new();
    assert_eq!(
        ports.end_users.raw_id(&body, &headers).as_deref(),
        Some("from-body")
    );
    let resolved = ports
        .end_users
        .resolve(Some("alice"), None)
        .await
        .expect("the end-user id resolves");
    assert_eq!(resolved.as_deref(), Some("alice"));
}

// dict(request.headers) decodes each value as latin-1, so a non-ASCII tag reaches the client tags
#[test]
fn header_tags_decode_latin1_values() {
    let metadata = CoreMetadata;
    let mut body: JsonObject = serde_json::from_str(r#"{"model": "m"}"#).expect("a request body");
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-litellm-tags",
        HeaderValue::from_bytes(b"jalape\xf1o, plain").expect("a non-ASCII header value"),
    );
    metadata.apply_header_tags(&mut body, &headers);
    let expected: JsonObject =
        serde_json::from_str(r#"{"metadata": {"tags": ["jalape\u00f1o", "plain"]}, "model": "m"}"#)
            .expect("the merged body");
    assert_eq!(body, expected);
}

// dict(request.headers) keeps the first value of a repeated header, as lowercased_headers does
#[test]
fn header_tags_keep_the_first_repeated_value() {
    let metadata = CoreMetadata;
    let mut body: JsonObject = serde_json::from_str(r#"{"model": "m"}"#).expect("a request body");
    let mut headers = HeaderMap::new();
    headers.append("x-litellm-tags", HeaderValue::from_static("first"));
    headers.append("x-litellm-tags", HeaderValue::from_static("second"));
    metadata.apply_header_tags(&mut body, &headers);
    let expected: JsonObject =
        serde_json::from_str(r#"{"metadata": {"tags": ["first"]}, "model": "m"}"#)
            .expect("the merged body");
    assert_eq!(body, expected);
}

// pre_call_utils seeds litellm_metadata on the routes it lists, keeping the request's own model
#[test]
fn pre_seed_fills_the_litellm_metadata_slot() {
    let metadata = CoreMetadata;
    let mut body: JsonObject = serde_json::from_str(r#"{"model": "m"}"#).expect("a request body");
    metadata.pre_seed(&mut body, "/v1/messages");
    let expected: JsonObject =
        serde_json::from_str(r#"{"litellm_metadata": {}, "model": "m"}"#).expect("the seeded body");
    assert_eq!(body, expected);
}

#[tokio::test]
async fn fetch_failure_keeps_each_slot_variant() {
    let swallowed = failure("lookup failed".to_owned(), None, None);
    assert!(matches!(&swallowed, SlotFailure::Swallowed(text) if text == "lookup failed"));

    let http = failure("not found".to_owned(), None, Some(404_u16));
    let SlotFailure::Http(exception) = &http else {
        panic!("an HTTPException status maps to the HTTP slot");
    };
    assert_eq!(exception.message, "not found");
    assert_eq!(exception.code, "404");

    let raised = ProxyException::new(ProxyExceptionInit {
        message: "budget exceeded".to_owned(),
        error_type: "budget_exceeded".to_owned(),
        param: Some("None".to_owned()),
        code: ExceptionCode::Status(429_i64),
        headers: BTreeMap::default(),
        openai_code: None,
        provider_specific_fields: BTreeMap::default(),
    });
    let answer = failure("ignored".to_owned(), Some(raised), Some(404));
    let SlotFailure::Raised(raised_exception) = &answer else {
        panic!("a raised exception wins over the HTTP status");
    };
    assert_eq!(raised_exception.message, "budget exceeded");

    let lookup = TeamSlotFailure::Lookup(Box::new(TeamLookupError::NoDatabase));
    assert!(matches!(lookup, TeamSlotFailure::Lookup(_)));
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn budget_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  max_budget: 100.0\n")
    .expect("the budget config loads")
}

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["central-auth-checks-tests"])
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

#[tokio::test]
async fn fetches_read_seeded_rows() {
    let (fixture, pool) = database().await;
    seed_rows(&pool).await;
    let store = Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    });
    let state = state_for(&budget_config());
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || Some(Arc::clone(&store)), &tasks)
        .expect("the shared ports build over the fixture store");
    assert_seeded_rows(&ports).await;
    assert!(ports.member_checks.memberships.is_some());
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

// the end-user read only fetches a row the restricted registry matches, so the seed carries one restriction
async fn seed_rows(pool: &Pool) {
    let client = pool.get().await.expect("a fixture connection");
    client
        .batch_execute(
            r#"
        INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias") VALUES ('team-1', 'Team One');
        INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email") VALUES ('user-1', 'user@example.com');
        INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "spend") VALUES ('litellm-proxy-budget', 'proxy@example.com', 12.5);
        INSERT INTO "LiteLLM_EndUserTable" ("user_id", "alias", "blocked") VALUES ('end-user-1', 'End One', TRUE);
        INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "max_budget", "created_by", "updated_by") VALUES ('budget-1', 5.0, 'seed', 'seed');
        INSERT INTO "LiteLLM_ProjectTable" ("project_id", "project_alias", "team_id", "created_by", "updated_by") VALUES ('project-1', 'Project One', 'team-1', 'seed', 'seed');
        INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id", "spend") VALUES ('user-1', 'team-1', 2.5);
    "#,
        )
        .await
        .expect("the seeded rows insert");
}

async fn assert_seeded_rows(ports: &CentralPorts) {
    assert_team_user_and_end_user(ports).await;
    let project = ports
        .fetches
        .project("project-1")
        .await
        .expect("the project reads")
        .expect("the seeded project exists");
    assert_eq!(project.project.project_id, "project-1");
    assert!(
        project
            .last_refreshed_at
            .is_some_and(|refreshed| refreshed > 1.0e9_f64),
        "the project cache stamp is the read clock, not zero or one"
    );
    assert_default_budget(ports).await;
    assert_membership(ports).await;
    assert_proxy_spend(ports).await;
}

async fn assert_team_user_and_end_user(ports: &CentralPorts) {
    let team = ports
        .fetches
        .team("team-1")
        .await
        .expect("the team reads")
        .expect("the seeded team exists");
    assert_eq!(team.team.fields.base.team_id, "team-1");

    let user = ports
        .fetches
        .user(UserFetch {
            user_id: "user-1",
            upsert: false,
        })
        .await
        .expect("the user reads")
        .expect("the seeded user exists");
    assert_eq!(user.user_id, "user-1");

    let end_user = ports
        .fetches
        .end_user(EndUserFetch {
            end_user_id: "end-user-1",
            token_end_user_max_budget: None,
            key_end_user_budget_id: None,
        })
        .await
        .expect("the end user reads")
        .expect("the seeded end user exists");
    assert_eq!(end_user.user_id, "end-user-1");
}

async fn assert_default_budget(ports: &CentralPorts) {
    let default_budget = ports
        .default_budget
        .key_default_budget("budget-1")
        .await
        .expect("the default budget reads")
        .expect("the seeded budget row exists");
    assert_eq!(default_budget.budget_id.as_deref(), Some("budget-1"));
    assert_eq!(default_budget.max_budget, Some(Decimal::new(5, 0)));
    let member_default = ports
        .member_checks
        .defaults
        .as_deref()
        .expect("the team member default source is built over the fixture store")
        .team_member_default("budget-1")
        .await
        .expect("the team member default budget reads")
        .expect("the seeded budget row is the team member default");
    assert_eq!(member_default.budget_id.as_deref(), Some("budget-1"));
    assert_eq!(member_default.max_budget, Some(Decimal::new(5, 0)));
}

async fn assert_membership(ports: &CentralPorts) {
    let memberships = ports
        .member_checks
        .memberships
        .as_deref()
        .expect("the member rows source is built over the fixture store");
    let membership = memberships
        .team_membership("user-1", "team-1")
        .await
        .expect("the membership reads")
        .expect("the seeded membership exists");
    assert_eq!(membership.team_id, "team-1");
}

async fn assert_proxy_spend(ports: &CentralPorts) {
    let proxy_spend = ports
        .fetches
        .global_spend("sk-token")
        .await
        .expect("the proxy spend reads")
        .expect("the seeded proxy budget row exists");
    assert_eq!(proxy_spend, Decimal::new(125, 1));
}

// the router the cells carry: one deployment named chat in access group group-a
fn router_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::from([("OPENAI_KEY".to_owned(), "sk-test".to_owned())]),
    }
    .load(
        r#"
router_settings:
  model_group_alias:
    alias-one: chat
model_list:
  - model_name: chat
    litellm_params:
      model: "openai/gpt-4o"
      api_key: os.environ/OPENAI_KEY
    model_info:
      id: deployment-1
      access_groups:
        - group-a
"#,
    )
    .expect("the router config loads")
}

type SpendCache = DualCache<LocalMemoryOps>;

fn spend_cache() -> Arc<SpendCache> {
    let memory = LocalMemoryOps::new(1_024_i64, Arc::new(|| 0.0_f64)).expect("the memory cache");
    Arc::new(DualCache::new(
        Arc::new(memory),
        None,
        DualCacheSettings {
            default_in_memory_ttl: None,
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: 1_000_usize,
            redis_delete_chunk_size: 1_000_usize,
        },
    ))
}

// no row behind a spend counter: every read of the job engine lands on its cache tier
struct NoSpendRows;

impl SpendCounterRows for NoSpendRows {
    type Error = Infallible;

    fn window_row(
        &self,
        _entity: WindowEntity,
        _entity_id: &str,
        _window_duration: &str,
    ) -> impl Future<Output = Result<Option<WindowSpendRow>, Infallible>> + Send {
        ready(Ok(None))
    }

    fn window_log_rows(
        &self,
        _entity: WindowEntity,
        _entity_id: &str,
        _window_start: DateTime<Utc>,
    ) -> impl Future<Output = Result<Vec<SpendAggregateRow>, Infallible>> + Send {
        ready(Ok(Vec::new()))
    }
}

impl DbSpendCounterRows for NoSpendRows {
    type Error = Infallible;

    fn spend_row(
        &self,
        _lookup: SpendRowLookup<'_>,
    ) -> impl Future<Output = Result<Option<DbSpendRow>, Infallible>> + Send {
        ready(Ok(None))
    }
}

struct NoSpendSources;

#[async_trait]
impl SourceSpendCache for NoSpendSources {
    async fn cached(&self, _cache_key: &str) -> Option<Json> {
        None
    }
}

struct DayDurations;

impl DurationParser for DayDurations {
    fn seconds(&self, _spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        Some(86_400_i64)
    }
}

struct PlainModels;

impl BedrockCatalog for PlainModels {
    fn base_model(&self, model: &str) -> String {
        model.to_owned()
    }

    fn prices_as_bedrock(&self, _base_model: &str) -> bool {
        false
    }
}

struct TestClock;

impl BudgetClock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).expect("the fixed clock")
    }

    fn uptime(&self) -> Duration {
        Duration::ZERO
    }
}

fn limiter_parts() -> LimiterParts {
    LimiterParts {
        durations: Box::new(DayDurations),
        catalog: Box::new(PlainModels),
        clock: Box::new(TestClock),
        spend_clock: Arc::new(|| 1_700_000_000.0_f64),
        budget_exceeded_status: 422,
        tasks: TaskTracker::new(),
    }
}

fn settlement_parts() -> SettlementParts<NoSpendRows> {
    SettlementParts {
        batch: Arc::new(SpendCounterScope::default()),
        reseed: Arc::new(SpendCounterReseed {
            rows: None,
            locks: LockRegistry::from(1_000_i64),
            clock: Box::new(TestClock),
            durations: Arc::new(DayDurations),
            tasks: TaskTracker::new(),
            gate: Arc::new(LoopBoundSemaphore {
                value: 25_usize,
                slot: Mutex::new(None),
            }),
            stall_tracker: Arc::new(DbLookupStallTracker {
                clock: SystemClock,
                last_hit: Mutex::new(None),
            }),
            deadline_seconds: 5.0_f64,
        }),
        sources: Arc::new(NoSpendSources),
    }
}

fn budget_services(cache: &Arc<SpendCache>) -> BudgetServices {
    BudgetServices::new::<LocalMemoryOps, NoSpendRows>(
        Arc::clone(cache),
        Some(settlement_parts()),
        limiter_parts(),
        false,
    )
    .expect("the budget services")
}

fn budgeted_end_user(user_id: &str, max_budget: i64) -> LiteLLMEndUserTable {
    serde_json::from_str(&format!(
        r#"{{"user_id":"{user_id}","blocked":false,"spend":0,
        "litellm_budget_table":{{"budget_id":"budget-1","max_budget":{max_budget}}}}}"#
    ))
    .expect("the end-user fixture decodes")
}

#[tokio::test]
async fn collaborators_exist_without_a_database_or_services() {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || None, &tasks)
        .expect("the shared ports build without a database");
    assert_empty_router(&ports.collaborators).await;
    assert_unverifiable_spend(&ports.collaborators).await;
    assert_no_alert_cell(&ports.collaborators, &tasks);
}

async fn assert_empty_router(collaborators: &CheckCollaborators) {
    assert!(
        collaborators
            .pricing
            .model_list("gpt-4o")
            .expect("the empty router still answers a model list")
            .is_empty()
    );
    assert!(!collaborators.view.has_deployment("gpt-4o"));
    assert!(
        collaborators
            .serving
            .groups_for("gpt-4o", None)
            .await
            .expect("the empty router serves no group")
            .is_empty()
    );
    collaborators
        .resources
        .check_vector_stores(&JsonObject::new(), None, None)
        .await
        .expect("without a store the vector store check skips");
    match collaborators.team_org.team_organization_id("team-1").await {
        Err(TeamOrganizationFailure::Other(message)) => {
            assert!(message.contains("No DB Connected"), "{message}");
        }
        other => panic!("no database is not an HTTPException, got {other:?}"),
    }
}

// the end user's spend query as the checks read it: no window and no per-pod fallback
fn end_user_spend_query(counter_key: &str) -> SpendQuery<'_> {
    SpendQuery {
        counter_key,
        fallback_spend: Decimal::ZERO,
        max_budget: None,
        window: WindowDescriptors {
            entity_type: None,
            entity_id: None,
            duration: None,
            start: None,
        },
        fallback_authoritative: false,
    }
}

async fn assert_unverifiable_spend(collaborators: &CheckCollaborators) {
    let query = end_user_spend_query("spend:end_user:end-user-1");
    match collaborators.spend.read_spend(&query).await {
        Err(SpendReadError::Unverifiable { counter_key }) => {
            assert_eq!(counter_key, "spend:end_user:end-user-1");
        }
        other => panic!("an empty budget cell cannot verify a spend, got {other:?}"),
    }
    let end_user = budgeted_end_user("end-user-1", 5);
    match collaborators
        .end_user_budget
        .check_budget(&end_user, "/v1/chat/completions")
        .await
    {
        Err(CommonChecksError::Spend(SpendReadError::Unverifiable { counter_key })) => {
            assert_eq!(counter_key, "spend:end_user:end-user-1");
        }
        other => panic!("an unreadable budget is refused, got {other:?}"),
    }
}

fn assert_no_alert_cell(collaborators: &CheckCollaborators, tasks: &TaskTracker) {
    collaborators
        .user_alerts
        .schedule_user_budget(UserBudgetAlert {
            spend: Decimal::new(1, 0),
            max_budget: Money::Finite(Decimal::new(10, 0)),
            user_id: "user-1".to_owned(),
            user_email: None,
            event_group: "user",
        });
    assert_eq!(tasks.len(), 0_usize, "an empty alerts cell drops the alert");
}

#[tokio::test]
async fn collaborators_answer_from_the_router_and_budget_cells() {
    let config = router_config();
    let state = state_for(&config);
    install_router_cell(&state, &config);
    install_budget_cell(&state);
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || None, &tasks)
        .expect("the shared ports build over the cells");
    assert_router_reads(&ports.collaborators).await;
    assert_budget_reads(&ports.collaborators).await;
}

fn install_router_cell(state: &Arc<ServerState>, config: &Config) {
    let views = RouterViews {
        handle: Arc::new(RouterHandle::new(Some(router_from_config(config, false)))),
    };
    *state
        .virtual_key_auth
        .central_ports
        .router
        .lock()
        .expect("the router cell locks") = Some(Arc::new(views));
}

fn install_budget_cell(state: &Arc<ServerState>) {
    let cache = spend_cache();
    cache
        .in_memory_cache
        .set_cache("spend:end_user:end-user-1", CacheValue::Integer(7), None)
        .expect("the seeded spend");
    let services = Arc::new(budget_services(&cache));
    *state
        .virtual_key_auth
        .central_ports
        .budget
        .lock()
        .expect("the budget cell locks") = Some(services);
}

async fn assert_router_reads(collaborators: &CheckCollaborators) {
    assert_router_model_reads(collaborators).await;
    assert_router_pricing_reads(collaborators);
}

async fn assert_router_model_reads(collaborators: &CheckCollaborators) {
    let list = collaborators
        .pricing
        .model_list("chat")
        .expect("the router lists the deployment");
    assert_eq!(list.len(), 1_usize);
    assert_eq!(
        list[0].model_info.get("id"),
        Some(&Json::Text("deployment-1".to_owned()))
    );
    assert!(collaborators.view.has_deployment("chat"));
    let groups = collaborators.view.access_groups("chat", None);
    assert!(groups.contains_key("group-a"));
    let serving = collaborators
        .serving
        .groups_for("chat", None)
        .await
        .expect("the router serves the deployment");
    assert!(serving.contains("group-a"));
    assert_eq!(
        collaborators.view.model_group_alias_target("alias-one"),
        Some("chat".to_owned())
    );
    assert!(
        collaborators
            .view
            .model_names()
            .iter()
            .any(|name| name == "chat")
    );
}

fn assert_router_pricing_reads(collaborators: &CheckCollaborators) {
    let group = collaborators
        .pricing
        .model_group_info("chat")
        .expect("the router reads the chat group")
        .expect("the chat group resolves");
    assert!(group.input_cost_per_token.is_some());
    assert!(group.output_cost_per_token.is_some());
    let info = collaborators
        .pricing
        .deployment_model_info("deployment-1", "chat")
        .expect("the deployment info reads")
        .expect("the registered deployment answers");
    assert!(info.get("id").is_some());
    let cost = collaborators
        .pricing
        .raw_cost_entry("gpt-4o")
        .expect("the bundled catalog prices gpt-4o");
    assert!(cost.contains_key("input_cost_per_token"));
    assert!(collaborators.pricing.zero_cost_cache().is_none());
    let identified = collaborators
        .provider
        .identify("gpt-4o")
        .expect("the bundled catalog identifies gpt-4o");
    assert_eq!(identified.provider, "openai");
    assert_eq!(identified.model, "gpt-4o");
    let pricing = &collaborators.pricing;
    assert!(format!("{pricing:?}").contains("RouterPricing"));
    let view = &collaborators.view;
    assert!(format!("{view:?}").contains("RouterDeployments"));
}

async fn assert_budget_reads(collaborators: &CheckCollaborators) {
    assert_seeded_spend(collaborators).await;
    assert_end_user_budget(collaborators).await;
}

async fn assert_seeded_spend(collaborators: &CheckCollaborators) {
    let query = end_user_spend_query("spend:end_user:end-user-1");
    let spend = collaborators
        .spend
        .read_spend(&query)
        .await
        .expect("the seeded spend reads");
    assert_eq!(spend, Decimal::new(7, 0));
}

async fn assert_end_user_budget(collaborators: &CheckCollaborators) {
    let end_user = budgeted_end_user("end-user-1", 5);
    match collaborators
        .end_user_budget
        .check_budget(&end_user, "/v1/chat/completions")
        .await
    {
        Err(CommonChecksError::Failure(failure)) => {
            let AuthFailure::BudgetExceeded {
                message,
                status_code,
                ..
            } = *failure
            else {
                panic!("an over-budget end user is a budget failure");
            };
            assert_eq!(
                message,
                "ExceededBudget: End User=end-user-1 over budget. Spend=7, Budget=5"
            );
            assert_eq!(status_code, Some(422_u16));
        }
        other => panic!("an over-budget end user is refused, got {other:?}"),
    }
    collaborators
        .end_user_budget
        .check_budget(&budgeted_end_user("end-user-1", 7), "/v1/chat/completions")
        .await
        .expect("a spend equal to the budget passes");
}

#[tokio::test]
async fn collaborators_read_seeded_budget_and_permission_rows() {
    let (fixture, pool) = database().await;
    seed_collaborator_rows(&pool).await;
    let store = Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    });
    let state = state_for(&budget_config());
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || Some(Arc::clone(&store)), &tasks)
        .expect("the shared ports build over the fixture store");
    assert_budget_rows(&ports).await;
    assert_permission_rows(&ports).await;
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

// the rows seed_rows leaves out: the tag, group and tenant budgets and the vector store permission
const COLLABORATOR_ROWS: &str = r#"
        UPDATE "LiteLLM_BudgetTable" SET "max_budget" = 12.5 WHERE "budget_id" = 'budget-1';
        INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "max_budget", "created_by", "updated_by")
            VALUES ('budget-org', 0, 'seed', 'seed');
        INSERT INTO "LiteLLM_TagTable" ("tag_name", "models", "spend", "budget_id")
            VALUES ('tag-a', ARRAY['m1'], 1.5, 'budget-1');
        INSERT INTO "LiteLLM_ModelAccessGroupBudgetTable" ("access_group_name", "spend", "budget_id")
            VALUES ('group-a', 3.5, 'budget-1');
        INSERT INTO "LiteLLM_OrganizationTable" ("organization_id", "organization_alias", "budget_id", "created_by", "updated_by")
            VALUES ('org-1', 'Org One', 'budget-org', 'seed', 'seed');
        UPDATE "LiteLLM_TeamTable" SET "organization_id" = 'org-1' WHERE "team_id" = 'team-1';
        INSERT INTO "LiteLLM_ObjectPermissionTable" ("object_permission_id", "vector_stores")
            VALUES ('perm-1', ARRAY['vs-1']::TEXT[]);
"#;

async fn seed_collaborator_rows(pool: &Pool) {
    seed_rows(pool).await;
    execute_rows(pool, COLLABORATOR_ROWS).await;
}

async fn execute_rows(pool: &Pool, rows: &str) {
    let client = pool.get().await.expect("a fixture connection");
    client
        .batch_execute(rows)
        .await
        .expect("the seeded rows insert");
}

async fn assert_budget_rows(ports: &CentralPorts) {
    let collaborators = &ports.collaborators;
    let tags = collaborators
        .tags
        .by_names(vec!["tag-a".to_owned()])
        .await
        .expect("the seeded tag budget reads");
    let tag = tags.first().expect("the seeded tag row exists");
    assert_eq!(tag.tag_name, "tag-a");
    assert_eq!(tag.spend, Decimal::new(15, 1));
    let budget = tag
        .litellm_budget_table
        .as_ref()
        .expect("the tag's budget relation");
    assert_eq!(budget.max_budget, Some(Decimal::new(125, 1)));
    let groups = collaborators
        .groups
        .by_names(vec!["group-a".to_owned()])
        .await
        .expect("the seeded group budget reads");
    let group = groups.first().expect("the seeded group row exists");
    assert_eq!(group.access_group_name, "group-a");
    assert_eq!(group.spend, Some(Decimal::new(35, 1)));
    let registry = collaborators
        .grants
        .budget_groups()
        .await
        .expect("the access group registry reads")
        .expect("the registry lists the seeded group");
    assert!(registry.contains("group-a"));
    assert_membership_and_team_rows(collaborators).await;
    assert_grant_objects(collaborators).await;
    assert_team_organization(collaborators).await;
}

async fn assert_membership_and_team_rows(collaborators: &CheckCollaborators) {
    let membership = collaborators
        .grants
        .membership("user-1", "team-1")
        .await
        .expect("the seeded membership reads")
        .expect("the seeded membership exists");
    assert_eq!(membership.team_id, "team-1");
    let team = collaborators
        .grants
        .team_object("team-1")
        .await
        .expect("the seeded team reads through the grant sources");
    assert_eq!(team.team.fields.base.team_id, "team-1");
}

async fn assert_grant_objects(collaborators: &CheckCollaborators) {
    let user = collaborators
        .grants
        .user_object("user-1")
        .await
        .expect("the seeded user reads through the grant sources")
        .expect("the seeded user exists");
    assert_eq!(user.user_id, "user-1");
    let project = collaborators
        .grants
        .project_object("project-1", 1.0e9_f64)
        .await
        .expect("the seeded project reads through the grant sources")
        .expect("the seeded project exists");
    assert_eq!(project.project.project_id, "project-1");
    let organization_row = collaborators
        .grants
        .organization("org-1")
        .await
        .expect("the seeded organization reads through the grant sources")
        .expect("the seeded organization exists");
    assert_eq!(organization_row.organization_id.as_deref(), Some("org-1"));
}

async fn assert_team_organization(collaborators: &CheckCollaborators) {
    let organization = collaborators
        .team_org
        .team_organization_id("team-1")
        .await
        .expect("the seeded team reads");
    assert_eq!(organization.as_deref(), Some("org-1"));
    match collaborators
        .team_org
        .team_organization_id("team-missing")
        .await
    {
        Err(TeamOrganizationFailure::Http) => {}
        other => panic!("a missing team is an HTTP failure, got {other:?}"),
    }
}

async fn assert_permission_rows(ports: &CentralPorts) {
    let collaborators = &ports.collaborators;
    let token = key_with_object_permission("perm-1");
    let allowed: JsonObject =
        serde_json::from_str(r#"{"retrieval_config":{"vector_store_id":"vs-1"}}"#)
            .expect("a request body");
    collaborators
        .resources
        .check_vector_stores(&allowed, Some(&token), None)
        .await
        .expect("the seeded permission allows the vector store");
    let denied: JsonObject =
        serde_json::from_str(r#"{"retrieval_config":{"vector_store_id":"vs-2"}}"#)
            .expect("a request body");
    match collaborators
        .resources
        .check_vector_stores(&denied, Some(&token), None)
        .await
    {
        Err(VectorStoreCheckError::Denied(denial)) => {
            assert_eq!(denial.code, "401");
            assert!(denial.message.contains("vs-2"), "{}", denial.message);
        }
        other => panic!("the fresh permission row denies vs-2, got {other:?}"),
    }
}

// the deployment view reads a team field only when it is text, never for any other JSON kind
#[test]
fn collaborators_read_text_model_info_fields() {
    let info: JsonObject =
        serde_json::from_str(r#"{"team_id":"team-1","id":7}"#).expect("a model info fixture");
    assert_eq!(
        super::model_access::text(&info, "team_id").as_deref(),
        Some("team-1")
    );
    assert!(super::model_access::text(&info, "id").is_none());
}

fn key_with_object_permission(permission_id: &str) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    fields.insert(
        "token".to_owned(),
        JsonData::String("sk-collaborator".to_owned()),
    );
    fields.insert(
        "object_permission_id".to_owned(),
        JsonData::String(permission_id.to_owned()),
    );
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key fixture constructs")
}
