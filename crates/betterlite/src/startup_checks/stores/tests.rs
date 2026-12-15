#![cfg(test)]

use std::sync::Arc;

use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::auth_user_lookup::ports::BudgetResetCalculator as _;
use betterlite_auth::jwt_claims::handler::AgentLookup as HandlerAgentLookup;
use betterlite_auth::jwt_keys::agent::AgentLookup;
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_config::sections::auth_cache::Settings as AuthCacheSettings;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::budget_reset_policy::cache_invalidation::GLOBAL_PROXY_SPEND_CACHE_KEY;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::{
    LITELLM_PROXY_ADMIN_NAME, LITELLM_PROXY_BUDGET_NAME,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_server::health_shared::probe::{SharedHealthProbe as _, SharedProbeCall};
use chrono::{NaiveDate, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::startup_checks::presence::DatabasePresence;
use crate::startup_checks::proxy_budget::{ProxyBudget, ProxyBudgetStore as _, seed_proxy_budget};
use crate::startup_checks::spend::GlobalSpendFetch as _;
use crate::startup_checks::stores::agents::RegistryAgents;
use crate::startup_checks::stores::budget_reset::BudgetResetPolicy;
use crate::startup_checks::stores::global_spend::DatabaseGlobalSpend;
use crate::startup_checks::stores::health_probe::DatabaseHealthProbe;
use crate::startup_checks::stores::proxy_budget::DatabaseProxyBudget;
use crate::startup_checks::stores::team_budgets::DatabaseTeamBudgets;
use crate::startup_checks::team_budgets::TeamMemberBudgetUpdater as _;

const COUNT_PROXY_SQL: &str =
    r#"SELECT COUNT(*) FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;
const PROXY_MAX_SQL: &str =
    r#"SELECT "max_budget" FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;
const PROXY_SPEND_SQL: &str =
    r#"SELECT "spend" FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;
const PROXY_DURATION_SQL: &str =
    r#"SELECT "budget_duration" FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;
const PROXY_RESET_FIXED_SQL: &str = r#"SELECT "budget_reset_at" = '2030-01-01T00:00:00'::timestamp FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;
const PROXY_RESET_BACKFILL_SQL: &str = r#"SELECT "budget_reset_at" = '2030-01-02T03:04:05'::timestamp FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;
const PROXY_RESET_LATER_SQL: &str = r#"SELECT "budget_reset_at" = '2031-01-01T00:00:00'::timestamp FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;
const PROXY_RESET_SET_SQL: &str = r#"SELECT "budget_reset_at" IS NOT NULL FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;
const SET_PROXY_SPEND_RESET_SQL: &str = r#"UPDATE "LiteLLM_UserTable" SET "spend" = 3.5, "budget_reset_at" = '2030-01-01T00:00:00'::timestamp WHERE "user_id" = 'litellm-proxy-budget'"#;
const SET_PROXY_RESET_LATER_SQL: &str = r#"UPDATE "LiteLLM_UserTable" SET "budget_reset_at" = '2031-01-01T00:00:00'::timestamp, "spend" = 3.0 WHERE "user_id" = 'litellm-proxy-budget'"#;
const TEAM_BUDGET_ID_SQL: &str = r#"SELECT "metadata"->>'team_member_budget_id' FROM "LiteLLM_TeamTable" WHERE "team_id" = 'team-1'"#;
const COUNT_TEAM_BUDGETS_SQL: &str =
    r#"SELECT COUNT(*) FROM "LiteLLM_BudgetTable" WHERE "budget_id" LIKE 'team-%'"#;

const SEED_TEAM_SQL: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "created_by", "updated_by")
VALUES ('custom-budget', 'seed', 'seed');
INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "metadata", "members_with_roles", "budget_duration")
VALUES ('team-1', 'Core Team', '{"owner":"ops"}'::jsonb,
    '[{"user_id":"user-new","role":"user"},{"user_id":"user-old","role":"user"}]'::jsonb, '30d');
INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id", "spend", "budget_id")
VALUES ('user-old', 'team-1', 3.5, NULL), ('user-override', 'team-1', 1.0, 'custom-budget');
"#;

const SEED_EXISTING_TEAM_BUDGET_SQL: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "max_budget", "budget_duration", "created_by", "updated_by")
VALUES ('team-budget-1', 25, '30d', 'seed', 'seed');
INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "metadata", "members_with_roles", "budget_duration")
VALUES ('team-1', 'Core Team', '{"team_member_budget_id":"team-budget-1"}'::jsonb,
    '[{"user_id":"user-new","role":"user"}]'::jsonb, '30d');
INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id", "spend", "budget_id")
VALUES ('user-new', 'team-1', 1.5, 'team-budget-1');
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn test_url() -> Option<SecretString> {
    Environment::parse_from(["startup-stores"])
        .url
        .map(SecretString::from)
}

struct Case {
    fixture: PostgresFixture,
    store: Arc<PostgresStore>,
}

impl Case {
    async fn new() -> Self {
        let fixture = PostgresFixture::provision_with_statements(
            test_url().as_ref(),
            catalog_statements(&PACKAGED_CATALOGS).unwrap(),
        )
        .resolve()
        .await
        .unwrap();
        let config = fixture.options.url.expose_secret().parse().unwrap();
        let manager = Manager::new(config, NoTls);
        let pool = Pool::builder(manager).max_size(2).build().unwrap();
        Self {
            fixture,
            store: Arc::new(PostgresStore { pool: Some(pool) }),
        }
    }

    fn handle(&self) -> DatabaseHandle {
        DatabaseHandle {
            store: Arc::clone(&self.store),
            availability: Arc::new(Availability::default()),
        }
    }

    async fn execute(&self, sql: &str) {
        self.store
            .session()
            .await
            .unwrap()
            .batch_execute(sql)
            .await
            .unwrap();
    }

    async fn close(self) {
        if let Some(pool) = &self.store.pool {
            pool.close();
        }
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

async fn query_text(store: &PostgresStore, sql: &str) -> Option<String> {
    let client = store.session().await.unwrap();
    let row = client.query_opt(sql, &[]).await.unwrap()?;
    row.get::<_, Option<String>>(0)
}

async fn query_f64(store: &PostgresStore, sql: &str) -> Option<f64> {
    let client = store.session().await.unwrap();
    let row = client.query_opt(sql, &[]).await.unwrap()?;
    row.get::<_, Option<f64>>(0)
}

async fn query_i64(store: &PostgresStore, sql: &str) -> i64 {
    let client = store.session().await.unwrap();
    client.query_one(sql, &[]).await.unwrap().get::<_, i64>(0)
}

async fn query_bool(store: &PostgresStore, sql: &str) -> bool {
    let client = store.session().await.unwrap();
    client.query_one(sql, &[]).await.unwrap().get::<_, bool>(0)
}

fn fixed_reset() -> Timestamp {
    Timestamp::Naive(
        NaiveDate::from_ymd_opt(2030, 1, 2)
            .unwrap()
            .and_hms_opt(3, 4, 5)
            .unwrap(),
    )
}

fn admin_token() -> SecretString {
    SecretString::from("admin-hash".to_owned())
}

async fn run_proxy_seed(
    store: &Arc<DatabaseProxyBudget>,
    reset: &Arc<BudgetResetPolicy>,
    max_budget: Decimal,
) {
    let tasks = TaskTracker::new();
    let budget = ProxyBudget {
        max_budget,
        budget_duration: Some("30d"),
        database: DatabasePresence::Present,
    };
    let task_store = Arc::clone(store);
    let task_reset = Arc::clone(reset);
    seed_proxy_budget(&budget, task_store, task_reset, &tasks).unwrap();
    tasks.close();
    tasks.wait().await;
}

async fn assert_single_proxy_row(case: &Case, max_budget: f64) {
    assert_eq!(query_i64(&case.store, COUNT_PROXY_SQL).await, 1_i64);
    assert_eq!(
        query_f64(&case.store, PROXY_MAX_SQL).await,
        Some(max_budget)
    );
    assert_eq!(
        query_text(&case.store, PROXY_DURATION_SQL).await.as_deref(),
        Some("30d")
    );
}

async fn membership_budget(case: &Case, user_id: &str) -> Option<String> {
    let sql = format!(
        r#"SELECT "budget_id" FROM "LiteLLM_TeamMembership" WHERE "team_id" = 'team-1' AND "user_id" = '{user_id}'"#
    );
    query_text(&case.store, &sql).await
}

async fn team_metadata(case: &Case, key: &str) -> Option<String> {
    let sql = format!(
        r#"SELECT "metadata"->>'{key}' FROM "LiteLLM_TeamTable" WHERE "team_id" = 'team-1'"#
    );
    query_text(&case.store, &sql).await
}

async fn team_budget_id(case: &Case) -> String {
    query_text(&case.store, TEAM_BUDGET_ID_SQL).await.unwrap()
}

async fn budget_f64(case: &Case, budget_id: &str) -> Option<f64> {
    let sql = format!(
        r#"SELECT "max_budget" FROM "LiteLLM_BudgetTable" WHERE "budget_id" = '{budget_id}'"#
    );
    query_f64(&case.store, &sql).await
}

async fn budget_text(case: &Case, budget_id: &str, column: &str) -> Option<String> {
    let sql = format!(
        r#"SELECT "{column}" FROM "LiteLLM_BudgetTable" WHERE "budget_id" = '{budget_id}'"#
    );
    query_text(&case.store, &sql).await
}

async fn budget_reset_is_set(case: &Case, budget_id: &str) -> bool {
    let sql = format!(
        r#"SELECT "budget_reset_at" IS NOT NULL FROM "LiteLLM_BudgetTable" WHERE "budget_id" = '{budget_id}'"#
    );
    query_bool(&case.store, &sql).await
}

fn teams(case: &Case) -> DatabaseTeamBudgets {
    DatabaseTeamBudgets::new(
        case.handle(),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    )
}

fn deployment() -> DeploymentSpec {
    let mut params = JsonObject::new();
    params.insert(
        "model".to_owned(),
        Json::Text("openai/gpt-4o-mini".to_owned()),
    );
    let mut info = JsonObject::new();
    info.insert("id".to_owned(), Json::Text("model-1".to_owned()));
    DeploymentSpec::new(
        "gpt".to_owned(),
        params,
        info,
        JsonObject::new(),
        String::new,
    )
    .unwrap()
}

fn probe_call(models: &[DeploymentSpec]) -> SharedProbeCall<'_> {
    SharedProbeCall {
        models,
        details: false,
        max_concurrency: None,
        skip_disabled: false,
        instrumentation: None,
    }
}

#[test]
fn budget_reset_calculator_computes_the_next_reset_and_rejects_invalid_durations() {
    let policy =
        BudgetResetPolicy::new(BudgetResetSettings::default(), TimeZoneDatabase::from_env());
    let reset = policy.reset_time("1d").unwrap();
    assert!(reset.utc() > Utc::now());
    let error = policy.reset_time("2mo").unwrap_err();
    assert!(
        error
            .message
            .contains("monthly resets only support one month")
    );
}

#[tokio::test]
async fn proxy_budget_seeded_twice_leaves_one_row() {
    let case = Case::new().await;
    let store = Arc::new(DatabaseProxyBudget::new(case.handle()));
    let reset = Arc::new(BudgetResetPolicy::new(
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    ));
    run_proxy_seed(&store, &reset, Decimal::new(50, 0)).await;
    assert_single_proxy_row(&case, 50.0_f64).await;
    assert!(query_bool(&case.store, PROXY_RESET_SET_SQL).await);
    case.execute(SET_PROXY_SPEND_RESET_SQL).await;
    run_proxy_seed(&store, &reset, Decimal::new(75, 0)).await;
    assert_single_proxy_row(&case, 75.0_f64).await;
    assert_eq!(query_f64(&case.store, PROXY_SPEND_SQL).await, Some(3.5_f64));
    assert!(query_bool(&case.store, PROXY_RESET_FIXED_SQL).await);
    case.close().await;
}

#[tokio::test]
async fn null_budget_reset_at_is_backfilled() {
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend", "max_budget", "budget_duration")
        VALUES ('litellm-proxy-budget', 4.5, 20, '30d')"#,
    )
    .await;
    let store = DatabaseProxyBudget::new(case.handle());
    store
        .backfill_null_budget_reset(LITELLM_PROXY_BUDGET_NAME, fixed_reset())
        .await
        .unwrap();
    assert!(query_bool(&case.store, PROXY_RESET_BACKFILL_SQL).await);
    assert_eq!(query_f64(&case.store, PROXY_SPEND_SQL).await, Some(0.0_f64));
    case.execute(SET_PROXY_RESET_LATER_SQL).await;
    store
        .backfill_null_budget_reset(LITELLM_PROXY_BUDGET_NAME, fixed_reset())
        .await
        .unwrap();
    assert!(query_bool(&case.store, PROXY_RESET_LATER_SQL).await);
    assert_eq!(query_f64(&case.store, PROXY_SPEND_SQL).await, Some(3.0_f64));
    case.close().await;
}

#[tokio::test]
async fn global_spend_warms_auth_cache_with_seeded_total() {
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', 12.5)"#,
    )
    .await;
    let cache = Arc::new(GatewayAuthCache::build(&AuthCacheSettings::default()).unwrap());
    let store = DatabaseGlobalSpend::new(case.handle(), Arc::clone(&cache));
    store.fetch_global_spend().await.unwrap();
    let cached = cache
        .cache
        .async_get(GLOBAL_PROXY_SPEND_CACHE_KEY, true)
        .await;
    let Some(Json::Number(number)) = cached else {
        panic!("the auth cache holds the seeded global spend");
    };
    assert_eq!(number.as_f64(), Some(12.5_f64));
    case.close().await;
}

#[tokio::test]
async fn global_spend_without_a_proxy_row_warms_the_cache_with_null() {
    let case = Case::new().await;
    let cache = Arc::new(GatewayAuthCache::build(&AuthCacheSettings::default()).unwrap());
    let store = DatabaseGlobalSpend::new(case.handle(), Arc::clone(&cache));
    store.fetch_global_spend().await.unwrap();
    let stored = cache
        .cache
        .in_memory_cache_for(GLOBAL_PROXY_SPEND_CACHE_KEY)
        .get_cache(GLOBAL_PROXY_SPEND_CACHE_KEY)
        .unwrap()
        .unwrap();
    assert_eq!(serde_json::to_string(&stored).unwrap(), "null");
    case.close().await;
}

#[tokio::test]
async fn default_team_budget_reaches_membership_row() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    teams(&case)
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap();
    let budget_id = team_budget_id(&case).await;
    assert!(budget_id.starts_with("team-Core-Team-budget-"));
    assert_eq!(team_metadata(&case, "owner").await.as_deref(), Some("ops"));
    assert_eq!(
        membership_budget(&case, "user-new").await.as_deref(),
        Some(budget_id.as_str())
    );
    assert_eq!(
        membership_budget(&case, "user-old").await.as_deref(),
        Some(budget_id.as_str())
    );
    assert_eq!(
        membership_budget(&case, "user-override").await.as_deref(),
        Some("custom-budget")
    );
    assert_eq!(
        query_f64(
            &case.store,
            r#"SELECT "spend" FROM "LiteLLM_TeamMembership" WHERE "user_id" = 'user-old'"#,
        )
        .await,
        Some(3.5_f64)
    );
    assert_team_budget_row(&case, &budget_id).await;
    case.close().await;
}

async fn assert_team_budget_row(case: &Case, budget_id: &str) {
    assert_eq!(budget_f64(case, budget_id).await, Some(25.0_f64));
    assert_eq!(
        budget_text(case, budget_id, "budget_duration")
            .await
            .as_deref(),
        Some("30d")
    );
    assert!(budget_reset_is_set(case, budget_id).await);
    assert_eq!(
        budget_text(case, budget_id, "created_by").await.as_deref(),
        Some(LITELLM_PROXY_ADMIN_NAME)
    );
}

#[tokio::test]
async fn default_team_budget_updates_the_existing_budget_row() {
    let case = Case::new().await;
    case.execute(SEED_EXISTING_TEAM_BUDGET_SQL).await;
    teams(&case)
        .update_member_budget("team-1", Some(Decimal::new(40, 0)), &admin_token())
        .await
        .unwrap();
    assert_eq!(team_budget_id(&case).await, "team-budget-1");
    assert_eq!(budget_f64(&case, "team-budget-1").await, Some(40.0_f64));
    assert_eq!(query_i64(&case.store, COUNT_TEAM_BUDGETS_SQL).await, 1_i64);
    assert_eq!(
        membership_budget(&case, "user-new").await.as_deref(),
        Some("team-budget-1")
    );
    case.close().await;
}

#[tokio::test]
async fn default_team_budget_none_clears_the_budget_maximum() {
    let case = Case::new().await;
    case.execute(SEED_EXISTING_TEAM_BUDGET_SQL).await;
    teams(&case)
        .update_member_budget("team-1", None, &admin_token())
        .await
        .unwrap();
    assert_eq!(budget_f64(&case, "team-budget-1").await, None);
    assert_eq!(
        membership_budget(&case, "user-new").await.as_deref(),
        Some("team-budget-1")
    );
    case.close().await;
}

#[tokio::test]
async fn default_team_budget_for_an_unknown_team_is_an_error() {
    let case = Case::new().await;
    let error = teams(&case)
        .update_member_budget("missing-team", Some(Decimal::new(10, 0)), &admin_token())
        .await
        .unwrap_err();
    assert_eq!(error.message, "Team not found, passed team_id=missing-team");
    case.close().await;
}

#[tokio::test]
async fn health_probe_answers_healthy_on_a_live_pool() {
    let case = Case::new().await;
    let probe = DatabaseHealthProbe::new(case.handle());
    let models = [deployment()];
    let result = probe.probe(probe_call(&models)).await.unwrap();
    assert_eq!(result.healthy_endpoints.len(), 1_usize);
    assert!(result.unhealthy_endpoints.is_empty());
    case.close().await;
}

#[tokio::test]
async fn health_probe_answers_unhealthy_on_a_closed_pool() {
    let case = Case::new().await;
    let probe = DatabaseHealthProbe::new(case.handle());
    case.store.pool.as_ref().unwrap().close();
    yield_now().await;
    let models = [deployment()];
    let result = probe.probe(probe_call(&models)).await.unwrap();
    assert!(result.healthy_endpoints.is_empty());
    assert_eq!(result.unhealthy_endpoints.len(), 1_usize);
    case.close().await;
}

#[test]
fn agent_lookup_answers_an_agent_added_after_build() {
    let registry = Arc::new(AgentRegistry::default());
    let jwt_lookup: Arc<dyn AgentLookup> = Arc::new(RegistryAgents::new(Arc::clone(&registry)));
    let handler_lookup: Arc<dyn HandlerAgentLookup> =
        Arc::new(RegistryAgents::new(Arc::clone(&registry)));
    assert!(jwt_lookup.get_agent_by_name("late_agent").is_none());
    let agent: AgentResponse = serde_json::from_str(
        r#"{"agent_id":"agent-1","agent_name":"late_agent","agent_card_params":{"model":"gpt-4o"}}"#,
    )
    .unwrap();
    registry.register_agent(agent);
    let agents = jwt_lookup.get_agent_list();
    assert_eq!(agents.len(), 1_usize);
    assert_eq!(agents[0].agent_name, "late_agent");
    assert_eq!(
        jwt_lookup.get_agent_by_id("agent-1").unwrap().agent_name,
        "late_agent"
    );
    assert_eq!(
        jwt_lookup.get_agent_by_name("late_agent").unwrap().agent_id,
        "agent-1"
    );
    drop(handler_lookup);
}
