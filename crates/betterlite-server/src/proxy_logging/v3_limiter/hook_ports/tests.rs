#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_cache::keys::TAG_REGISTRY_OVERFLOW;
use betterlite_auth::auth_cache::payload::PayloadError;
use betterlite_auth::auth_read::table::AuthReadError;
use betterlite_auth::auth_tag_budgets::cache::{CachedValue, TagBudgetCache};
use betterlite_auth::auth_tag_budgets::groups::ModelAccessGroupBudget;
use betterlite_auth::auth_tag_budgets::registry::TAG_REGISTRY_TAKE;
use betterlite_auth::auth_tag_budgets::rows::BudgetRows;
use betterlite_auth::end_user_registry::REGISTRY_ERROR_TTL;
use betterlite_auth::rejection_provider::{
    PROXY_LLM_PROVIDER_FALLBACK, resolve_llm_provider_for_rate_limit,
};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::database_failures::Settings as DatabaseFailuresSettings;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_context::local_ttl_cache::dual::{DualLocalCache, Ttl};
use betterlite_core::shadow_requests::surfaces::environment::empty_cache;
use betterlite_db::managed_resource_rows::tag::TagTable;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_rate_limit::limiter_records::{TagRateLimit, TagRateLimitResolver as _};
use betterlite_rate_limit::request_scopes::deployment_health::DeploymentRef;
use betterlite_rate_limit::token_estimation::services::{
    GenAiTranslationRequest, ResponsesInput as _, ResponsesInputRequest, TokenCounterRequest,
};
use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use betterlite_router::routing_state::Settings as CounterSettings;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::runtime::runtime_counter;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::timeout;
use tokio_postgres::NoTls;

use super::tags::{HookTagResolver, StoreTagRows};
use super::{HookPortInputs, hook_ports};
use crate::proxy_logging::v3_limiter::HookPorts;
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::tests::router_from_config;
use crate::routes::tests::empty_config;
use crate::routing::routing_value_store::{local_store, wall_clock};

const ROUTER_CONFIG: &str = r#"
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

const SEED_SQL: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "rpm_limit", "tpm_limit", "created_by", "updated_by")
    VALUES ('budget-1', 10, 20, 'seed', 'seed');
INSERT INTO "LiteLLM_TagTable" ("tag_name", "models", "spend", "budget_id")
    VALUES ('tag-a', ARRAY['m1'], 1.5, 'budget-1');
"#;

const DELETE_SQL: &str = r#"
DELETE FROM "LiteLLM_TagTable";
DELETE FROM "LiteLLM_BudgetTable";
"#;

struct RecordingTagCache {
    tags: Mutex<BTreeMap<String, TagTable>>,
    registries: Mutex<BTreeMap<String, Json>>,
    registry_ttls: Mutex<BTreeMap<String, f64>>,
    reads: Mutex<Vec<String>>,
}

impl RecordingTagCache {
    const fn new() -> Self {
        Self {
            tags: Mutex::new(BTreeMap::new()),
            registries: Mutex::new(BTreeMap::new()),
            registry_ttls: Mutex::new(BTreeMap::new()),
            reads: Mutex::new(Vec::new()),
        }
    }

    fn seed(&self, key: &str, tag: TagTable) {
        let mut tags = self.tags.lock().unwrap_or_else(PoisonError::into_inner);
        tags.insert(key.to_owned(), tag);
    }

    fn tag(&self, key: &str) -> Option<TagTable> {
        let tags = self.tags.lock().unwrap_or_else(PoisonError::into_inner);
        tags.get(key).cloned()
    }

    fn registry_answer(&self, key: &str) -> Option<Json> {
        let registries = self
            .registries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        registries.get(key).cloned()
    }

    fn registry_ttl(&self, key: &str) -> Option<f64> {
        let ttls = self
            .registry_ttls
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        ttls.get(key).copied()
    }

    fn reads(&self) -> Vec<String> {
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

    async fn read_group(&self, _key: &str) -> Result<Option<ModelAccessGroupBudget>, PayloadError> {
        Ok(None)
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
            CachedValue::Group(_) => {}
            CachedValue::Registry(answer) => {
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
        }
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        f64::MAX
    }
}

struct FailingTagCache;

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

fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("the fixture JSON parses")
}

fn router_config() -> Config {
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    ConfigLoader { lookup }
        .load(ROUTER_CONFIG)
        .expect("the router config loads")
}

fn failure_counters(config: &Config) -> Arc<RouterCounters<RoutingStateStore>> {
    let local = local_store(&config.sections.local_ttl_cache, wall_clock())
        .expect("the local routing store builds");
    let settings = CounterSettings {
        sync_interval: None,
        default_sync_interval: config.sections.routing_state.default_sync_interval,
        should_batch_redis_writes: config.sections.routing_state_store.redis_host.is_some(),
    };
    Arc::new(RouterCounters::new(settings, Arc::new(local), None))
}

fn tokenizer() -> Arc<Counter> {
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

fn responses_cache() -> Arc<DualLocalCache> {
    Arc::new(empty_cache().expect("the responses cache builds"))
}

fn base_inputs(
    router: Arc<RouterHandle>,
    store: Option<Arc<PostgresStore>>,
    tag_cache: Arc<dyn TagBudgetCache>,
    counters: Arc<RouterCounters<RoutingStateStore>>,
) -> HookPortInputs {
    HookPortInputs {
        router,
        store,
        tag_cache,
        agents: Arc::new(AgentRegistry::default()),
        tokenizer: tokenizer(),
        failure_counters: counters,
        responses_cache: responses_cache(),
        deadline_seconds: DatabaseFailuresSettings::default().deadline_seconds,
    }
}

fn ports_for(
    router: Arc<RouterHandle>,
    store: Option<Arc<PostgresStore>>,
    tag_cache: Arc<dyn TagBudgetCache>,
    counters: Arc<RouterCounters<RoutingStateStore>>,
) -> HookPorts {
    hook_ports(base_inputs(router, store, tag_cache, counters))
}

fn empty_router_ports() -> HookPorts {
    ports_for(
        Arc::new(RouterHandle::default()),
        None,
        Arc::new(RecordingTagCache::new()),
        failure_counters(&empty_config()),
    )
}

const fn translation_request(contents: &Json) -> GenAiTranslationRequest<'_> {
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

const fn token_request<'request>(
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

fn model_name(row: &Json) -> Option<&str> {
    let Json::Object(fields) = row else {
        return None;
    };
    let Some(Json::Text(name)) = fields.get("model_name") else {
        return None;
    };
    Some(name.as_str())
}

fn expected_tag_limits() -> BTreeMap<String, TagRateLimit> {
    BTreeMap::from([(
        String::from("tag-a"),
        TagRateLimit {
            rpm_limit: Some(10_i64),
            tpm_limit: Some(20_i64),
        },
    )])
}

#[tokio::test]
async fn hook_ports_without_router_answers_empty_router_ports() {
    let counters = failure_counters(&empty_config());
    counters
        .increment_failures_for_minute("deployment-one")
        .expect("the failure counter records");
    let ports = ports_for(
        Arc::new(RouterHandle::default()),
        None,
        Arc::new(RecordingTagCache::new()),
        Arc::clone(&counters),
    );
    let deployments = ports
        .health
        .deployments_for_model("chat")
        .await
        .expect("the health read answers");
    assert_eq!(deployments, None);
    let failures = ports
        .health
        .failures_this_minute("deployment-one")
        .await
        .expect("the failure read answers");
    assert_eq!(failures, 0_i64);
    let snapshot = ports.router.as_ref().expect("the router port is installed");
    assert!(matches!(snapshot.model_list(), Ok(None)));
    let resolved = ports.native.resolve("openai/gpt-4o-mini");
    assert!(matches!(
        &resolved,
        Err(ResolutionError::MissingProvider { model }) if model == "openai/gpt-4o-mini"
    ));
    assert_eq!(ports.model_groups.resolve("chat-alias"), None);
}

#[tokio::test]
async fn hook_ports_follow_the_router_installed_on_the_same_handle() {
    let handle = Arc::new(RouterHandle::default());
    let ports = ports_for(
        Arc::clone(&handle),
        None,
        Arc::new(RecordingTagCache::new()),
        failure_counters(&empty_config()),
    );
    let router = router_from_config(&router_config(), bool::default());
    assert!(handle.install(router));
    let deployments = ports
        .health
        .deployments_for_model("chat")
        .await
        .expect("the health read answers");
    assert_eq!(
        deployments,
        Some(vec![DeploymentRef {
            id: Some(String::from("deployment-one")),
        }])
    );
    let missing = ports
        .health
        .deployments_for_model("missing")
        .await
        .expect("the missing model answers");
    assert_eq!(missing, Some(Vec::new()));
}

#[tokio::test]
async fn hook_ports_health_counts_failures_per_deployment() {
    let handle = Arc::new(RouterHandle::default());
    let counters = failure_counters(&empty_config());
    let ports = ports_for(
        Arc::clone(&handle),
        None,
        Arc::new(RecordingTagCache::new()),
        Arc::clone(&counters),
    );
    let router = router_from_config(&router_config(), bool::default());
    assert!(handle.install(router));
    let before = ports
        .health
        .failures_this_minute("deployment-one")
        .await
        .expect("the failure read answers");
    assert_eq!(before, 0_i64);
    for _ in 0..2_u8 {
        counters
            .increment_failures_for_minute("deployment-one")
            .expect("the failure counter records");
    }
    let recorded = ports
        .health
        .failures_this_minute("deployment-one")
        .await
        .expect("the failure read answers");
    assert_eq!(recorded, 2_i64);
    let other = ports
        .health
        .failures_this_minute("deployment-two")
        .await
        .expect("the failure read answers");
    assert_eq!(other, 0_i64);
}

#[tokio::test]
async fn hook_ports_router_snapshot_and_native_resolution_read_the_installed_router() {
    let handle = Arc::new(RouterHandle::default());
    let ports = ports_for(
        Arc::clone(&handle),
        None,
        Arc::new(RecordingTagCache::new()),
        failure_counters(&empty_config()),
    );
    let router = router_from_config(&router_config(), bool::default());
    assert!(handle.install(router));
    let deployment_port = ports.router.as_ref().expect("the router port is installed");
    let rows = deployment_port
        .model_list()
        .expect("the snapshot reads")
        .expect("the snapshot is present");
    let names: Vec<&str> = rows.iter().filter_map(model_name).collect();
    assert_eq!(names, vec!["chat", "other"]);
    let expected = vec![
        json(r#"{"model_name":"chat","litellm_params":{"model":"openai/gpt-4o-mini"}}"#),
        json(r#"{"model_name":"other","litellm_params":{"model":"openai/gpt-4o-mini"}}"#),
    ];
    assert_eq!(rows.as_ref(), expected.as_slice());
    let serialized = serde_json::to_string(rows.as_ref()).expect("the snapshot serializes");
    assert!(!serialized.contains("sk-secret-router-key"));
    assert!(!serialized.contains("api_key"));
    let resolved = ports
        .native
        .resolve("openai/gpt-4o-mini")
        .expect("the native resolution");
    assert_eq!(resolved.model, "gpt-4o-mini");
    assert_eq!(resolved.provider.slug(), "openai");
}

#[tokio::test]
async fn hook_ports_rejection_attribution_reads_configured_deployments_only() {
    let handle = Arc::new(RouterHandle::default());
    let ports = ports_for(
        Arc::clone(&handle),
        None,
        Arc::new(RecordingTagCache::new()),
        failure_counters(&empty_config()),
    );
    let router = router_from_config(&router_config(), bool::default());
    assert!(handle.install(router));
    let deployment_port = ports.router.as_ref().expect("the router port is installed");
    let configured = resolve_llm_provider_for_rate_limit(
        Some("chat"),
        ports.native.as_ref(),
        deployment_port.as_ref(),
    );
    assert_eq!(
        configured,
        (String::from("gpt-4o-mini"), String::from("openai"))
    );
    let alias = resolve_llm_provider_for_rate_limit(
        Some("chat-alias"),
        ports.native.as_ref(),
        deployment_port.as_ref(),
    );
    assert_eq!(
        alias,
        (
            String::from("chat-alias"),
            String::from(PROXY_LLM_PROVIDER_FALLBACK)
        )
    );
}

#[tokio::test]
async fn hook_ports_translation_reads_the_installed_router() {
    let handle = Arc::new(RouterHandle::default());
    let ports = ports_for(
        Arc::clone(&handle),
        None,
        Arc::new(RecordingTagCache::new()),
        failure_counters(&empty_config()),
    );
    let router = router_from_config(&router_config(), bool::default());
    assert!(handle.install(router));
    let contents = json(r#"[{"parts":[{"text":"hi"}]}]"#);
    let translated = ports
        .translation
        .translate_generate_content(&translation_request(&contents))
        .expect("the installed router translates");
    assert_eq!(
        translated.messages,
        json(r#"[{"role":"user","content":"hi"}]"#)
    );
}

#[tokio::test]
async fn hook_ports_model_groups_read_the_installed_router() {
    let handle = Arc::new(RouterHandle::default());
    let ports = ports_for(
        Arc::clone(&handle),
        None,
        Arc::new(RecordingTagCache::new()),
        failure_counters(&empty_config()),
    );
    let mut router = router_from_config(&router_config(), bool::default());
    router.aliases.insert(
        String::from("unsupported-alias"),
        AliasTarget::Unsupported(Json::Null),
    );
    router.aliases.insert(
        String::from("empty-alias"),
        AliasTarget::Name(String::new()),
    );
    router.aliases.insert(
        String::from("missing-model-alias"),
        AliasTarget::Item {
            model: None,
            hidden: None,
        },
    );
    assert!(handle.install(router));
    assert_eq!(
        ports.model_groups.resolve("chat-alias").as_deref(),
        Some("chat")
    );
    assert_eq!(
        ports.model_groups.resolve("hidden-alias").as_deref(),
        Some("chat")
    );
    assert_eq!(ports.model_groups.resolve("unsupported-alias"), None);
    assert_eq!(ports.model_groups.resolve("empty-alias"), None);
    assert_eq!(ports.model_groups.resolve("missing-model-alias"), None);
    assert_eq!(ports.model_groups.resolve("unknown"), None);
}

#[tokio::test]
async fn hook_ports_health_reports_a_malformed_alias_error() {
    let handle = Arc::new(RouterHandle::default());
    let ports = ports_for(
        Arc::clone(&handle),
        None,
        Arc::new(RecordingTagCache::new()),
        failure_counters(&empty_config()),
    );
    let mut router = router_from_config(&router_config(), bool::default());
    router.aliases.insert(
        String::from("broken-alias"),
        AliasTarget::Item {
            model: Some(Json::Text(String::from("chat"))),
            hidden: None,
        },
    );
    assert!(handle.install(router));
    let error = ports
        .health
        .deployments_for_model("broken-alias")
        .await
        .expect_err("the malformed alias fails");
    assert!(!error.message.is_empty());
    let snapshot = ports.router.as_ref().expect("the router port is installed");
    let rows = snapshot
        .model_list()
        .expect("the snapshot reads")
        .expect("the snapshot is present");
    let names: Vec<&str> = rows.iter().filter_map(model_name).collect();
    assert_eq!(names, vec!["chat", "other"]);
}

#[tokio::test]
async fn hook_ports_tags_resolve_limits_through_cache() {
    let (fixture, pool) = database().await;
    run_sql(&pool, SEED_SQL).await;
    let store = Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    });
    let cache = Arc::new(RecordingTagCache::new());
    let tag_cache: Arc<dyn TagBudgetCache> = Arc::<RecordingTagCache>::clone(&cache);
    let ports = ports_for(
        Arc::new(RouterHandle::default()),
        Some(store),
        tag_cache,
        failure_counters(&empty_config()),
    );
    let first = ports.tags.resolve(&[String::from("tag-a")]).await;
    assert_eq!(first, expected_tag_limits());
    let cached = cache.tag("tag:tag-a").expect("the resolved tag is cached");
    assert_eq!(cached.tag_name, "tag-a");
    let budget = cached
        .litellm_budget_table
        .expect("the cached tag keeps its budget");
    assert_eq!(budget.rpm_limit, Some(10_i64));
    assert_eq!(budget.tpm_limit, Some(20_i64));
    assert_eq!(
        cache.registry_answer("tag_registry"),
        Some(Json::List(vec![Json::Text(String::from("tag-a"))]))
    );
    assert_eq!(cache.registry_ttl("tag_registry"), Some(f64::MAX));
    run_sql(&pool, DELETE_SQL).await;
    let second = ports.tags.resolve(&[String::from("tag-a")]).await;
    assert_eq!(second, expected_tag_limits());
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn hook_ports_tags_without_store_ignore_cache_and_answer_empty() {
    let cache = Arc::new(RecordingTagCache::new());
    let tag: TagTable = serde_json::from_str(
        r#"{"tag_name":"tag-a","models":[],"spend":0.0,"litellm_budget_table":{"budget_id":"budget-1","rpm_limit":10,"tpm_limit":20}}"#,
    )
    .expect("the tag fixture parses");
    cache.seed("tag:tag-a", tag);
    let tag_cache: Arc<dyn TagBudgetCache> = Arc::<RecordingTagCache>::clone(&cache);
    let ports = ports_for(
        Arc::new(RouterHandle::default()),
        None,
        tag_cache,
        failure_counters(&empty_config()),
    );
    let resolved = ports.tags.resolve(&[String::from("tag-a")]).await;
    assert!(resolved.is_empty());
    assert!(cache.reads().is_empty());
}

#[tokio::test]
async fn hook_ports_tags_fail_open_on_cache_read_error() {
    let ports = ports_for(
        Arc::new(RouterHandle::default()),
        Some(Arc::new(PostgresStore { pool: None })),
        Arc::new(FailingTagCache),
        failure_counters(&empty_config()),
    );
    let resolved = ports.tags.resolve(&[String::from("tag-a")]).await;
    assert!(resolved.is_empty());
}

#[tokio::test]
async fn hook_ports_tags_fail_open_on_store_failure() {
    let cache = Arc::new(RecordingTagCache::new());
    let tag_cache: Arc<dyn TagBudgetCache> = Arc::<RecordingTagCache>::clone(&cache);
    let rows: Arc<dyn BudgetRows<TagTable>> = Arc::new(StoreTagRows {
        store: Some(Arc::new(PostgresStore { pool: None })),
        deadline_seconds: DatabaseFailuresSettings::default().deadline_seconds,
    });
    let failure = rows
        .registry_rows(TAG_REGISTRY_TAKE)
        .await
        .expect_err("the missing pool fails the registry read");
    assert!(matches!(
        failure.source.as_ref(),
        AuthReadError::Repository(DbError::NoDbConnected)
    ));
    let resolver = HookTagResolver {
        database: true,
        tag_cache,
        rows,
        deadline: Duration::from_secs(10),
    };
    let limits = resolver.resolve(&[String::from("tag-a")]).await;
    assert!(limits.is_empty());
    assert!(cache.reads().contains(&String::from("tag:tag-a")));
}

#[tokio::test]
async fn hook_ports_store_rows_report_missing_database() {
    let cache = Arc::new(RecordingTagCache::new());
    let tag_cache: Arc<dyn TagBudgetCache> = Arc::<RecordingTagCache>::clone(&cache);
    let rows: Arc<dyn BudgetRows<TagTable>> = Arc::new(StoreTagRows {
        store: None,
        deadline_seconds: DatabaseFailuresSettings::default().deadline_seconds,
    });
    let failure = rows
        .registry_rows(TAG_REGISTRY_TAKE)
        .await
        .expect_err("the missing store fails the registry read");
    assert!(matches!(
        failure.source.as_ref(),
        AuthReadError::Repository(DbError::NoDbConnected)
    ));
    let resolver = HookTagResolver {
        database: true,
        tag_cache,
        rows,
        deadline: Duration::from_secs(10),
    };
    let limits = resolver.resolve(&[String::from("tag-a")]).await;
    assert!(limits.is_empty());
    assert!(cache.reads().contains(&String::from("tag:tag-a")));
    assert_eq!(
        cache.registry_answer("tag_registry"),
        Some(Json::Text(String::from(TAG_REGISTRY_OVERFLOW)))
    );
    assert_eq!(cache.registry_ttl("tag_registry"), Some(REGISTRY_ERROR_TTL));
}

#[tokio::test]
async fn hook_ports_tags_fail_open_when_pool_checkout_stalls() {
    let (fixture, pool) = database().await;
    run_sql(&pool, SEED_SQL).await;
    let held = pool.get().await.expect("the held fixture client");
    let cache = Arc::new(RecordingTagCache::new());
    let mut inputs = base_inputs(
        Arc::new(RouterHandle::default()),
        Some(Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        })),
        Arc::<RecordingTagCache>::clone(&cache),
        failure_counters(&empty_config()),
    );
    inputs.deadline_seconds = 0.2_f64;
    let ports = hook_ports(inputs);
    let resolved = timeout(
        Duration::from_secs(5),
        ports.tags.resolve(&[String::from("tag-a")]),
    )
    .await
    .expect("the tag lookup finishes within the configured deadline");
    assert!(resolved.is_empty());
    assert!(cache.reads().contains(&String::from("tag:tag-a")));
    drop(held);
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

#[test]
fn hook_ports_agents_answer_registered_policy() {
    let agents = Arc::new(AgentRegistry::default());
    let ports = hook_ports(HookPortInputs {
        router: Arc::new(RouterHandle::default()),
        store: None,
        tag_cache: Arc::new(RecordingTagCache::new()),
        agents: Arc::clone(&agents),
        tokenizer: tokenizer(),
        failure_counters: failure_counters(&empty_config()),
        responses_cache: responses_cache(),
        deadline_seconds: DatabaseFailuresSettings::default().deadline_seconds,
    });
    assert!(ports.agents.agent_by_id("agent-1").is_none());
    let agent: AgentResponse = serde_json::from_str(
        r#"{"agent_id":"agent-1","agent_name":"planner","agent_card_params":{},"rpm_limit":11,"tpm_limit":22}"#,
    )
    .expect("the agent fixture parses");
    agents.register_agent(agent);
    let policy = ports
        .agents
        .agent_by_id("agent-1")
        .expect("the registered agent policy");
    assert_eq!(policy.agent_id, "agent-1");
    assert_eq!(policy.agent_name, "planner");
    assert_eq!(policy.rpm_limit, Some(11_i64));
    assert_eq!(policy.tpm_limit, Some(22_i64));
    assert!(ports.agents.agent_by_id("missing").is_none());
}

#[test]
fn hook_ports_translation_wraps_generate_content() {
    let ports = empty_router_ports();
    let contents = json(r#"[{"parts":[{"text":"hi"}]}]"#);
    let translated = ports
        .translation
        .translate_generate_content(&translation_request(&contents))
        .expect("the owned translation");
    assert_eq!(
        translated.messages,
        json(r#"[{"role":"user","content":"hi"}]"#)
    );
    assert_eq!(translated.tools, None);
    assert_eq!(translated.tool_choice, None);
    let invalid = Json::Text(String::from("not contents"));
    assert_eq!(
        ports
            .translation
            .translate_generate_content(&translation_request(&invalid)),
        None
    );
}

#[test]
fn hook_ports_responses_wrap_cached_input() {
    let ports = empty_router_ports();
    let input = json(r#""hi""#);
    let messages = ports
        .responses
        .transform_responses_api_input(&ResponsesInputRequest {
            input: &input,
            instructions: Some("follow"),
        });
    assert_eq!(
        messages,
        vec![
            json(r#"{"role":"system","content":"follow"}"#),
            json(r#"{"role":"user","content":"hi"}"#),
        ]
    );
    let invalid = json("{}");
    let skipped = ports
        .responses
        .transform_responses_api_input(&ResponsesInputRequest {
            input: &invalid,
            instructions: None,
        });
    assert!(skipped.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn hook_ports_responses_replay_cached_tool_calls_to_the_counter() {
    let cache = responses_cache();
    let definition = serde_json::from_str::<CacheValue>(
        r#"{"id":"call-1","type":"function","function":{"name":"lookup","arguments":"{\"query\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}"}}"#,
    )
    .expect("the cached tool call fixture parses");
    cache.set("call-1", definition, Ttl::Absent);
    let ports = hook_ports(HookPortInputs {
        responses_cache: Arc::clone(&cache),
        ..base_inputs(
            Arc::new(RouterHandle::default()),
            None,
            Arc::new(RecordingTagCache::new()),
            failure_counters(&empty_config()),
        )
    });
    let input = json(r#"[{"type":"function_call_output","call_id":"call-1","output":"result"}]"#);
    let messages = ports
        .responses
        .transform_responses_api_input(&ResponsesInputRequest {
            input: &input,
            instructions: None,
        });
    assert_eq!(
        messages,
        vec![
            json(
                r#"{"role":"assistant","tool_calls":[{"id":"call-1","type":"function","function":{"name":"lookup","arguments":"{\"query\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}"},"index":0}]}"#
            ),
            json(r#"{"role":"tool","content":"result","tool_call_id":"call-1"}"#),
        ]
    );
    let replayed_tokens = count_messages(&ports, &messages).await;
    let tool_messages = vec![json(
        r#"{"role":"tool","content":"result","tool_call_id":"call-1"}"#,
    )];
    let result_tokens = count_messages(&ports, &tool_messages).await;
    assert!(replayed_tokens > result_tokens);
}

async fn count_messages(ports: &HookPorts, messages: &[Json]) -> i64 {
    ports
        .input_tokens
        .count_tokens(&token_request(Some(messages), None))
        .await
        .expect("the messages are counted")
}

#[tokio::test(flavor = "multi_thread")]
async fn hook_ports_input_tokens_count_through_counter() {
    let ports = empty_router_ports();
    let text = json(r#""hello world""#);
    let counted = ports
        .input_tokens
        .count_tokens(&token_request(None, Some(&text)))
        .await;
    assert_eq!(counted, Some(2_i64));
    let empty = Json::Text(String::new());
    let zero = ports
        .input_tokens
        .count_tokens(&token_request(None, Some(&empty)))
        .await;
    assert_eq!(zero, Some(0_i64));
    let messages = vec![json(r#"{"role":"user","content":"hi"}"#)];
    let failed = ports
        .input_tokens
        .count_tokens(&token_request(Some(&messages), Some(&text)))
        .await;
    assert_eq!(failed, None);
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Pool) {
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

async fn run_sql(pool: &Pool, sql: &str) {
    let client = pool.get().await.expect("the fixture client");
    client
        .batch_execute(sql)
        .await
        .expect("the fixture SQL runs");
}
