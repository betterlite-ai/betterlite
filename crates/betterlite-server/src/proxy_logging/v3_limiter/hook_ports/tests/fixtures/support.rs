use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_cache::payload::PayloadError;
use betterlite_auth::auth_tag_budgets::cache::{CachedValue, TagBudgetCache};
use betterlite_auth::auth_tag_budgets::groups::ModelAccessGroupBudget;
use betterlite_auth::auth_tag_budgets::rows::{BudgetRows, TagBudgetRowsFailure};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::database_failures::Settings as DatabaseFailuresSettings;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::managed_resource_rows::tag::TagTable;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::source::CatalogStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_rate_limit::limiter_records::TagRateLimit;
use betterlite_rate_limit::token_estimation::services::{
    GenAiTranslationRequest, TokenCounterRequest,
};
use betterlite_router::routing_state::Settings as CounterSettings;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::local_store;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::runtime::runtime_counter;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_postgres::NoTls;

use super::super::{HookPortInputs, hook_ports};
use crate::proxy_logging::v3_limiter::HookPorts;
use crate::proxy_router::handle::RouterHandle;
use crate::routes::tests::empty_config;
use crate::routing::routing_value_store::wall_clock;

pub(super) const ROUTER_CONFIG: &str = r#"
model_list:
  - model_name: "chat"
    litellm_params:
      model: "openai/gpt-4o-mini"
      api_key: "sk-secret-router-key"
    model_info:
      id: "deployment-one"
  - model_name: "other"
    litellm_params:
      model: "openai/gpt-4o-mini"
    model_info:
      id: "deployment-two"
router_settings:
  model_group_alias:
    "chat-alias": "chat"
    "hidden-alias":
      model: "chat"
      hidden: true
"#;

pub(super) const SEED_SQL: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "rpm_limit", "tpm_limit", "created_by", "updated_by")
    VALUES ('budget-1', 10, 20, 'seed', 'seed');
INSERT INTO "LiteLLM_TagTable" ("tag_name", "models", "spend", "budget_id")
    VALUES ('tag-a', ARRAY['m1'], 1.5, 'budget-1');
"#;

pub(super) const DELETE_SQL: &str = r#"
DELETE FROM "LiteLLM_TagTable";
DELETE FROM "LiteLLM_BudgetTable";
"#;

pub(super) struct RecordingTagCache {
    tags: Mutex<BTreeMap<String, TagTable>>,
    groups: Mutex<BTreeMap<String, ModelAccessGroupBudget>>,
    registries: Mutex<BTreeMap<String, Json>>,
    registry_ttls: Mutex<BTreeMap<String, f64>>,
    reads: Mutex<Vec<String>>,
}

impl RecordingTagCache {
    pub(super) const fn new() -> Self {
        Self {
            tags: Mutex::new(BTreeMap::new()),
            groups: Mutex::new(BTreeMap::new()),
            registries: Mutex::new(BTreeMap::new()),
            registry_ttls: Mutex::new(BTreeMap::new()),
            reads: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn seed(&self, key: &str, tag: TagTable) {
        let mut tags = self.tags.lock().unwrap_or_else(PoisonError::into_inner);
        tags.insert(key.to_owned(), tag);
    }

    pub(super) fn seed_group(&self, key: &str, group: ModelAccessGroupBudget) {
        let mut groups = self.groups.lock().unwrap_or_else(PoisonError::into_inner);
        groups.insert(key.to_owned(), group);
    }

    pub(super) fn seed_registry(&self, key: &str, answer: &Json, ttl: f64) {
        let mut registries = self
            .registries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        registries.insert(key.to_owned(), answer.clone());
        drop(registries);
        let mut ttls = self
            .registry_ttls
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        ttls.insert(key.to_owned(), ttl);
    }

    pub(super) fn tag(&self, key: &str) -> Option<TagTable> {
        let tags = self.tags.lock().unwrap_or_else(PoisonError::into_inner);
        tags.get(key).cloned()
    }

    pub(super) fn registry_answer(&self, key: &str) -> Option<Json> {
        let registries = self
            .registries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        registries.get(key).cloned()
    }

    pub(super) fn registry_ttl(&self, key: &str) -> Option<f64> {
        let ttls = self
            .registry_ttls
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        ttls.get(key).copied()
    }

    pub(super) fn reads(&self) -> Vec<String> {
        let reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        reads.clone()
    }
}

#[async_trait]
impl TagBudgetCache for RecordingTagCache {
    async fn read_tag(&self, key: &str) -> Result<Option<TagTable>, PayloadError> {
        let mut reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        reads.push(key.to_owned());
        drop(reads);
        let tags = self.tags.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(tags.get(key).cloned())
    }

    async fn read_group(&self, key: &str) -> Result<Option<ModelAccessGroupBudget>, PayloadError> {
        let groups = self.groups.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(groups.get(key).cloned())
    }

    async fn read_registry(&self, key: &str) -> Result<Option<Json>, AuthCacheError> {
        let registries = self
            .registries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(registries.get(key).cloned())
    }

    async fn write(
        &self,
        key: &str,
        value: CachedValue<'_>,
        ttl: f64,
    ) -> Result<(), AuthCacheError> {
        match value {
            CachedValue::Tag(tag) => {
                let mut tags = self.tags.lock().unwrap_or_else(PoisonError::into_inner);
                tags.insert(key.to_owned(), tag.clone());
            }
            CachedValue::Group(group) => {
                let mut groups = self.groups.lock().unwrap_or_else(PoisonError::into_inner);
                groups.insert(key.to_owned(), group.clone());
            }
            CachedValue::Registry(answer) => self.seed_registry(key, answer, ttl),
        }
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        f64::MAX
    }
}

pub(super) struct FailingTagCache;

#[async_trait]
impl TagBudgetCache for FailingTagCache {
    async fn read_tag(&self, _key: &str) -> Result<Option<TagTable>, PayloadError> {
        let error = serde_json::from_str::<i64>("not a number")
            .expect_err("the fixture text is not a number");
        Err(PayloadError::Json(error))
    }

    async fn read_group(&self, _key: &str) -> Result<Option<ModelAccessGroupBudget>, PayloadError> {
        Ok(None)
    }

    async fn read_registry(&self, _key: &str) -> Result<Option<Json>, AuthCacheError> {
        Ok(None)
    }

    async fn write(
        &self,
        _key: &str,
        _value: CachedValue<'_>,
        _ttl: f64,
    ) -> Result<(), AuthCacheError> {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        f64::MAX
    }
}

pub(super) struct HoldingRows {
    pub(super) entered: Notify,
    pub(super) release: Notify,
}

pub(super) fn holding_rows() -> Arc<HoldingRows> {
    Arc::new(HoldingRows {
        entered: Notify::new(),
        release: Notify::new(),
    })
}

pub(super) async fn wait_for_rows(rows: &HoldingRows) {
    timeout(Duration::from_secs(2), rows.entered.notified())
        .await
        .expect("the holding lookup reaches the registry rows");
}

#[async_trait]
impl BudgetRows<TagTable> for HoldingRows {
    async fn by_names(&self, _names: Vec<String>) -> Result<Vec<TagTable>, TagBudgetRowsFailure> {
        Ok(Vec::new())
    }

    async fn registry_rows(&self, _take: i64) -> Result<Vec<TagTable>, TagBudgetRowsFailure> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(Vec::new())
    }
}

pub(super) fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("the fixture JSON parses")
}

pub(super) fn router_config() -> Config {
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    ConfigLoader { lookup }
        .load(ROUTER_CONFIG)
        .expect("the router config loads")
}

pub(super) fn failure_counters(config: &Config) -> Arc<RouterCounters<RoutingStateStore>> {
    let local = local_store(&config.sections.local_ttl_cache, wall_clock())
        .expect("the local routing store builds");
    let settings = CounterSettings {
        sync_interval: None,
        default_sync_interval: config.sections.routing_state.default_sync_interval,
        should_batch_redis_writes: config.sections.routing_state_store.redis_host.is_some(),
    };
    Arc::new(RouterCounters::new(settings, Arc::new(local), None))
}

pub(super) fn tokenizer() -> Arc<Counter> {
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let config: Config = ConfigLoader { lookup }
        .load("general_settings:\n  master_key: test-master\n")
        .expect("the tokenizer config loads");
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
        .expect("the proxy policy resolves");
    let client =
        Arc::new(ProxiedClient::outbound(&Arc::new(policy)).expect("the outbound client builds"));
    let catalog = BundledCatalog::default().get();
    let counter =
        runtime_counter(&config, &client, &catalog).expect("the tokenizer counter builds");
    Arc::new(counter)
}

pub(super) fn responses_cache() -> Arc<ToolCallStore> {
    Arc::new(ToolCallStore::new(Arc::new(|| 0.0_f64)).expect("the responses cache builds"))
}

pub(super) fn key_auth(api_key: &str) -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        String::from("api_key"),
        JsonData::String(api_key.to_owned()),
    )])))
    .expect("the key auth builds")
}

pub(super) fn ports_with_cache(cache: Arc<ToolCallStore>) -> HookPorts {
    let mut inputs = base_inputs(
        Arc::new(RouterHandle::default()),
        None,
        Arc::new(RecordingTagCache::new()),
        failure_counters(&empty_config()),
    );
    inputs.responses_cache = cache;
    hook_ports(inputs)
}

pub(super) fn base_inputs(
    router: Arc<RouterHandle>,
    store: Option<Arc<PostgresStore>>,
    tag_cache: Arc<dyn TagBudgetCache>,
    counters: Arc<RouterCounters<RoutingStateStore>>,
) -> HookPortInputs {
    let model_cost = Arc::new(CatalogStore::bundled());
    HookPortInputs {
        router,
        store,
        tag_cache,
        agents: Arc::new(AgentRegistry::default()),
        tokenizer: tokenizer(),
        catalog: Arc::clone(&model_cost.load().catalog),
        model_cost,
        failure_counters: counters,
        responses_cache: responses_cache(),
        master_key: false,
        deadline_seconds: DatabaseFailuresSettings::default().deadline_seconds,
    }
}

pub(super) fn installed_ports(handle: Arc<RouterHandle>) -> HookPorts {
    hook_ports(base_inputs(
        handle,
        None,
        Arc::new(RecordingTagCache::new()),
        failure_counters(&empty_config()),
    ))
}

pub(super) fn tag_a() -> TagTable {
    serde_json::from_str(
        r#"{"tag_name":"tag-a","models":[],"spend":0.0,"litellm_budget_table":{"budget_id":"budget-1","rpm_limit":10,"tpm_limit":20}}"#,
    )
    .expect("the tag fixture parses")
}

pub(super) fn tag_c() -> TagTable {
    let mut tag = tag_a();
    tag.tag_name = String::from("tag-c");
    if let Some(budget) = tag.litellm_budget_table.as_mut() {
        budget.rpm_limit = Some(5_i64);
        budget.tpm_limit = None;
    }
    tag
}

pub(super) fn seed_lock_tags(cache: &RecordingTagCache) {
    cache.seed("tag:tag-a", tag_a());
    cache.seed("tag:tag-c", tag_c());
    let mut tpm_tag = tag_a();
    tpm_tag.tag_name = String::from("tag-d");
    if let Some(budget) = tpm_tag.litellm_budget_table.as_mut() {
        budget.rpm_limit = None;
        budget.tpm_limit = Some(7_i64);
    }
    cache.seed("tag:tag-d", tpm_tag);
    let mut budgetless = tag_a();
    budgetless.tag_name = String::from("tag-e");
    budgetless.litellm_budget_table = None;
    cache.seed("tag:tag-e", budgetless);
    let mut zerolimits = tag_a();
    zerolimits.tag_name = String::from("tag-f");
    if let Some(budget) = zerolimits.litellm_budget_table.as_mut() {
        budget.rpm_limit = None;
        budget.tpm_limit = None;
    }
    cache.seed("tag:tag-f", zerolimits);
}

pub(super) fn lock_tag_names() -> Vec<String> {
    vec![
        String::from("tag-a"),
        String::from("tag-c"),
        String::from("tag-d"),
        String::from("tag-e"),
        String::from("tag-f"),
        String::from("tag-b"),
    ]
}

pub(super) fn tag_ports(
    store: Option<Arc<PostgresStore>>,
    cache: &Arc<RecordingTagCache>,
    deadline_seconds: f64,
) -> HookPorts {
    let mut inputs = base_inputs(
        Arc::new(RouterHandle::default()),
        store,
        Arc::<RecordingTagCache>::clone(cache),
        failure_counters(&empty_config()),
    );
    inputs.deadline_seconds = deadline_seconds;
    hook_ports(inputs)
}

pub(super) const fn translation_request(contents: &Json) -> GenAiTranslationRequest<'_> {
    GenAiTranslationRequest {
        model: "gemini-2.5-flash",
        contents,
        config: None,
        system_instruction: None,
        system_instruction_snake: None,
        tools: None,
        tool_config: None,
        tool_config_snake: None,
    }
}

pub(super) const fn token_request<'request>(
    messages: Option<&'request [Json]>,
    text: Option<&'request Json>,
) -> TokenCounterRequest<'request> {
    TokenCounterRequest {
        model: "gemini-embedding-001",
        messages,
        text,
        tools: None,
        tool_choice: None,
    }
}

pub(super) fn model_name(row: &Json) -> Option<&str> {
    let Json::Object(fields) = row else {
        return None;
    };
    let Some(Json::Text(name)) = fields.get("model_name") else {
        return None;
    };
    Some(name.as_str())
}

pub(super) fn expected_tag_limits() -> BTreeMap<String, TagRateLimit> {
    BTreeMap::from([(String::from("tag-a"), tag_limit(Some(10_i64), Some(20_i64)))])
}

pub(super) fn expected_lock_limits() -> BTreeMap<String, TagRateLimit> {
    let mut limits = expected_tag_limits();
    limits.insert(String::from("tag-c"), tag_limit(Some(5_i64), None));
    limits.insert(String::from("tag-d"), tag_limit(None, Some(7_i64)));
    limits
}

fn tag_limit(rpm: Option<i64>, tpm: Option<i64>) -> TagRateLimit {
    TagRateLimit {
        rpm_limit: rpm,
        tpm_limit: tpm,
    }
}

pub(super) fn group_a() -> ModelAccessGroupBudget {
    ModelAccessGroupBudget {
        access_group_name: String::from("group-a"),
        spend: Decimal::new(15, 1),
        max_budget: None,
    }
}

pub(super) async fn count_messages(ports: &HookPorts, messages: &[Json]) -> i64 {
    ports
        .input_tokens
        .count_tokens(&token_request(Some(messages), None))
        .await
        .expect("the messages are counted")
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["b10318-hook-ports-tests"])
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

pub(super) async fn run_sql(pool: &Pool, sql: &str) {
    let client = pool.get().await.expect("the fixture client");
    client
        .batch_execute(sql)
        .await
        .expect("the fixture SQL runs");
}
