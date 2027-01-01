#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::auth_cache::keys::TAG_REGISTRY_OVERFLOW;
use betterlite_auth::auth_read::table::AuthReadError;
use betterlite_auth::auth_tag_budgets::cache::{CachedValue, TagBudgetCache};
use betterlite_auth::auth_tag_budgets::registry::TAG_REGISTRY_TAKE;
use betterlite_auth::auth_tag_budgets::rows::BudgetRows;
use betterlite_auth::end_user_registry::REGISTRY_ERROR_TTL;
use betterlite_auth::rejection_provider::{
    PROXY_LLM_PROVIDER_FALLBACK, resolve_llm_provider_for_rate_limit,
};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::database_failures::Settings as DatabaseFailuresSettings;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_context::local_ttl_cache::dual::Ttl;
use betterlite_db::managed_resource_rows::tag::TagTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_models::source::CatalogStore;
use betterlite_rate_limit::dynamic_limits::ports::DynamicLimitRouter as _;
use betterlite_rate_limit::limiter_records::TagRateLimitResolver as _;
use betterlite_rate_limit::request_scopes::deployment_health::DeploymentRef;
use betterlite_rate_limit::token_estimation::services::ResponsesInputRequest;
use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use tokio::task::JoinSet;
use tokio::time::{Instant, pause, resume, timeout};
use tokio_util::task::TaskTracker;

use super::estimation_ports::OwnedTranslation;
use super::tags::{HookTagResolver, RecordingCache, StoreTagRows};
use super::{HookPortInputs, hook_ports};
use crate::app::callbacks::catalog::prometheus::router::LiveRouterPorts;
use crate::proxy_logging::session_hooks::fields::caller_tool_calls;
use crate::proxy_logging::testing::proxy_logging;
use crate::proxy_logging::v3_limiter::{V3LimiterInputs, v3_limiter};
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::tests::router_from_config;
use crate::router_views::RouterViews;
use crate::routes::tests::empty_config;
use crate::state::end_user_identity::wall_clock;

use self::fixtures::{
    DELETE_SQL, FailingTagCache, RecordingTagCache, SEED_SQL, base_inputs, count_messages,
    database, expected_lock_limits, expected_tag_limits, failure_counters, group_a, holding_rows,
    installed_ports, json, key_auth, lock_tag_names, model_name, ports_with_cache, responses_cache,
    router_config, run_sql, seed_lock_tags, tag_a, tag_c, tag_ports, token_request, tokenizer,
    translation_request, wait_for_rows,
};

#[path = "tests/fixtures/support.rs"]
mod fixtures;

#[tokio::test]
async fn hook_ports_without_router_answers_empty_router_ports() {
    let counters = failure_counters(&empty_config());
    counters
        .increment_failures_for_minute("deployment-one")
        .expect("the failure counter records");
    let ports = hook_ports(base_inputs(
        Arc::new(RouterHandle::default()),
        None,
        Arc::new(RecordingTagCache::new()),
        Arc::clone(&counters),
    ));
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

const LIMITED_MODEL: &str = "
model_list:
  - model_name: moderation
    litellm_params:
      model: openai/omni-moderation-latest
      default_api_key_rpm_limit: 0
      default_api_key_tpm_limit: 120
router_settings:
  model_group_alias: {alias: moderation}
";

#[tokio::test]
async fn v3_pre_call_reads_deployment_defaults_after_router_installation() {
    let handle = Arc::new(RouterHandle::default());
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(LIMITED_MODEL)
    .unwrap();
    let limiter = v3_limiter(V3LimiterInputs {
        settings: config.sections.rate_limiter_settings,
        health_settings: config.sections.dynamic_rate_limit_health.clone(),
        usage_cache: proxy_logging().unwrap().logging.internal_usage_cache(),
        tasks: Arc::new(TaskTracker::new()),
        ports: installed_ports(Arc::clone(&handle)),
    });
    let groups = &limiter.hook.assembly.model_groups;
    let catalog = groups.deployment_catalog().unwrap();
    assert_eq!(catalog.model_list("moderation"), None);
    assert!(
        handle
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    assert_eq!(catalog.model_list("moderation").unwrap().len(), 1);
    let data = serde_json::from_str(r#"{"model":"alias"}"#).unwrap();
    let descriptors = limiter
        .hook
        .build_request_rate_limit_descriptors(&key_auth("sk-test"), &data, Some("moderation"))
        .await
        .unwrap();
    assert_eq!(descriptors.len(), 1);
    assert_eq!(descriptors[0].key, "model_per_key");
    assert!(descriptors[0].value.ends_with(":moderation"));
    let limits = descriptors[0].rate_limit.as_ref().unwrap();
    assert_eq!(limits.requests_per_unit, Some(0));
    assert_eq!(limits.tokens_per_unit, Some(120));
}

#[tokio::test]
async fn hook_ports_follow_the_router_installed_on_the_same_handle() {
    let handle = Arc::new(RouterHandle::default());
    let ports = installed_ports(Arc::clone(&handle));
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
    let ports = hook_ports(base_inputs(
        Arc::clone(&handle),
        None,
        Arc::new(RecordingTagCache::new()),
        Arc::clone(&counters),
    ));
    let router = router_from_config(&router_config(), bool::default());
    assert!(handle.install(router));
    let before = ports
        .health
        .failures_this_minute("deployment-one")
        .await
        .expect("the failure read answers");
    assert_eq!(before, 0_i64);
    counters
        .increment_failures_for_minute("deployment-one")
        .expect("the failure counter records");
    counters
        .increment_failures_for_minute("deployment-one")
        .expect("the failure counter records");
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
    let ports = installed_ports(Arc::clone(&handle));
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
    let ports = installed_ports(Arc::clone(&handle));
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
    let store = Arc::new(CatalogStore::bundled());
    let translation = OwnedTranslation::new(
        Arc::clone(&handle),
        Arc::clone(&store),
        &store.load().catalog,
    );
    let before =
        translation.select_resolution(|resolution, _| resolution.known_model_names.clone());
    let router = router_from_config(&router_config(), bool::default());
    assert!(handle.install(router));
    let after = translation.select_resolution(|resolution, _| resolution.known_model_names.clone());
    assert!(before.is_empty());
    assert_eq!(
        after,
        BTreeSet::from([String::from("chat"), String::from("other")])
    );
}

fn router_with_malformed_groups() -> ProxyRouter {
    let mut router = router_from_config(&router_config(), bool::default());
    let indexes = Arc::make_mut(router.indexes.get_mut().unwrap());
    for (name, target) in [
        ("unsupported-alias", AliasTarget::Unsupported(Json::Null)),
        ("empty-alias", AliasTarget::Name(String::new())),
        (
            "missing-model-alias",
            AliasTarget::Item {
                model: None,
                hidden: None,
            },
        ),
    ] {
        indexes.aliases.insert(String::from(name), target);
    }
    router
}

#[tokio::test]
async fn hook_ports_model_groups_read_the_installed_router() {
    let handle = Arc::new(RouterHandle::default());
    let ports = installed_ports(Arc::clone(&handle));
    assert!(handle.install(router_with_malformed_groups()));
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
    let live = handle.get().unwrap();
    let mut next = live.indexes_snapshot();
    Arc::make_mut(&mut next).aliases.insert(
        String::from("chat-alias"),
        AliasTarget::Name(String::from("other")),
    );
    *live.indexes.write().unwrap() = next;
    assert_eq!(
        ports.model_groups.resolve("chat-alias").as_deref(),
        Some("other")
    );
}

#[tokio::test]
async fn hook_ports_health_reports_a_malformed_alias_error() {
    let handle = Arc::new(RouterHandle::default());
    let ports = installed_ports(Arc::clone(&handle));
    let mut router = router_from_config(&router_config(), bool::default());
    let indexes = Arc::make_mut(router.indexes.get_mut().unwrap());
    indexes.aliases.insert(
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
    let ports = hook_ports(base_inputs(
        Arc::new(RouterHandle::default()),
        Some(store),
        tag_cache,
        failure_counters(&empty_config()),
    ));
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
    cache.seed("tag:tag-a", tag_a());
    let tag_cache: Arc<dyn TagBudgetCache> = Arc::<RecordingTagCache>::clone(&cache);
    let ports = hook_ports(base_inputs(
        Arc::new(RouterHandle::default()),
        None,
        tag_cache,
        failure_counters(&empty_config()),
    ));
    let resolved = ports.tags.resolve(&[String::from("tag-a")]).await;
    assert!(resolved.is_empty());
    assert!(cache.reads().is_empty());
}

#[tokio::test]
async fn hook_ports_tags_fail_open_on_cache_read_error() {
    let ports = hook_ports(base_inputs(
        Arc::new(RouterHandle::default()),
        Some(Arc::new(PostgresStore { pool: None })),
        Arc::new(FailingTagCache),
        failure_counters(&empty_config()),
    ));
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
async fn hook_ports_tags_preserve_cached_limits_when_pool_exhausted() {
    let (fixture, pool) = database().await;
    let held = pool.get().await.expect("the held fixture client");
    let cache = Arc::new(RecordingTagCache::new());
    cache.seed("tag:tag-a", tag_a());
    let store = Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    });
    let ports = tag_ports(Some(store), &cache, 0.2_f64);
    let names = [String::from("tag-a"), String::from("tag-b")];
    let resolved = timeout(Duration::from_secs(5), ports.tags.resolve(&names))
        .await
        .expect("the tag lookup finishes within the configured deadline");
    assert_eq!(resolved, expected_tag_limits());
    assert!(cache.reads().contains(&String::from("tag:tag-a")));
    assert!(cache.reads().contains(&String::from("tag:tag-b")));
    drop(held);
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn hook_ports_tags_cap_infinite_deadline_when_pool_exhausted() {
    let (fixture, pool) = database().await;
    let held = pool.get().await.expect("the held fixture client");
    let cache = Arc::new(RecordingTagCache::new());
    cache.seed("tag:tag-a", tag_a());
    let store = Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    });
    let ports = tag_ports(Some(store), &cache, f64::INFINITY);
    let names = [String::from("tag-a"), String::from("tag-b")];
    pause();
    let started = Instant::now();
    let resolved = timeout(Duration::from_secs(120), ports.tags.resolve(&names))
        .await
        .expect("the infinite deadline falls back to a finite timeout");
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_secs(60));
    assert!(elapsed <= Duration::from_millis(60_001));
    assert_eq!(resolved, expected_tag_limits());
    assert!(cache.reads().contains(&String::from("tag:tag-a")));
    assert!(cache.reads().contains(&String::from("tag:tag-b")));
    resume();
    drop(held);
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn hook_ports_tags_bound_registry_lock_wait() {
    let pending_rows = holding_rows();
    let shared_rows = Arc::clone(&pending_rows);
    let rows: Arc<dyn BudgetRows<TagTable>> = shared_rows;
    let first_lookup = HookTagResolver {
        database: true,
        tag_cache: Arc::new(RecordingTagCache::new()),
        rows,
        deadline: Duration::from_secs(10),
    };
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { first_lookup.resolve(&[String::from("tag-b")]).await });
    wait_for_rows(&pending_rows).await;
    let cache = Arc::new(RecordingTagCache::new());
    seed_lock_tags(&cache);
    let resolver = HookTagResolver {
        database: true,
        tag_cache: Arc::<RecordingTagCache>::clone(&cache),
        rows: Arc::new(StoreTagRows {
            store: None,
            deadline_seconds: DatabaseFailuresSettings::default().deadline_seconds,
        }),
        deadline: Duration::from_millis(200),
    };
    let names = lock_tag_names();
    let limits = timeout(Duration::from_secs(5), resolver.resolve(&names))
        .await
        .expect("the tag lookup leaves the held registry lock within its deadline");
    assert_eq!(limits, expected_lock_limits());
    assert_eq!(cache.registry_answer("tag_registry"), None);
    assert!(cache.reads().contains(&String::from("tag:tag-a")));
    assert!(cache.reads().contains(&String::from("tag:tag-b")));
    pending_rows.release.notify_one();
    let finished = tasks
        .join_next()
        .await
        .expect("the holding lookup finishes")
        .expect("the holding lookup succeeds");
    assert!(finished.is_empty());
}

#[tokio::test]
async fn hook_ports_tags_cap_unrepresentable_resolver_deadline() {
    let cache = Arc::new(RecordingTagCache::new());
    cache.seed("tag:tag-a", tag_a());
    let resolver = HookTagResolver {
        database: true,
        tag_cache: Arc::<RecordingTagCache>::clone(&cache),
        rows: holding_rows(),
        deadline: Duration::MAX,
    };
    let names = [String::from("tag-a"), String::from("tag-b")];
    pause();
    let started = Instant::now();
    let limits = timeout(Duration::from_secs(120), resolver.resolve(&names))
        .await
        .expect("the unrepresentable deadline falls back to a finite timeout");
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_secs(60));
    assert!(elapsed <= Duration::from_millis(60_001));
    assert_eq!(limits, expected_tag_limits());
    assert!(cache.reads().contains(&String::from("tag:tag-a")));
    assert!(cache.reads().contains(&String::from("tag:tag-b")));
    resume();
}

#[tokio::test]
async fn hook_ports_recording_cache_delegates_cache_reads() {
    let inner = RecordingTagCache::new();
    inner.seed("tag:tag-a", tag_a());
    inner.seed_group("group-a", group_a());
    let registry = json(r#"["tag-a"]"#);
    inner.seed_registry("tag_registry", &registry, f64::MAX);
    let cache = RecordingCache {
        cache: &inner,
        hits: Mutex::new(BTreeMap::new()),
    };
    let cached = cache.read_tag("tag:tag-a").await.expect("read tag");
    assert_eq!(inner.reads(), vec![String::from("tag:tag-a")]);
    assert_eq!(cached.map(|tag| tag.tag_name), Some(String::from("tag-a")));
    assert_eq!(
        cache.read_group("group-a").await.expect("read group"),
        Some(group_a())
    );
    assert_eq!(
        cache
            .read_registry("tag_registry")
            .await
            .expect("read registry"),
        Some(registry)
    );
    let written = tag_c();
    cache
        .write("tag:tag-c", CachedValue::Tag(&written), 5.0_f64)
        .await
        .expect("write tag");
    let stored = inner.tag("tag:tag-c").expect("the wrapper writes the tag");
    assert_eq!(stored.tag_name, "tag-c");
    assert_eq!(cache.management_ttl().to_bits(), f64::MAX.to_bits());
}

#[test]
fn hook_ports_agents_answer_registered_policy() {
    let agents = Arc::new(AgentRegistry::default());
    let model_cost = Arc::new(CatalogStore::bundled());
    let ports = hook_ports(HookPortInputs {
        router: Arc::new(RouterHandle::default()),
        store: None,
        tag_cache: Arc::new(RecordingTagCache::new()),
        agents: Arc::clone(&agents),
        tokenizer: tokenizer(),
        catalog: Arc::clone(&model_cost.load().catalog),
        model_cost,
        failure_counters: failure_counters(&empty_config()),
        responses_cache: responses_cache(),
        master_key: false,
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
    let ports = installed_ports(Arc::new(RouterHandle::default()));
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
    let ports = installed_ports(Arc::new(RouterHandle::default()));
    let auth = key_auth("sk-test");
    let input = json(r#""hi""#);
    let messages = ports
        .responses
        .transform_responses_api_input(&ResponsesInputRequest {
            input: &input,
            instructions: Some("follow"),
            auth: &auth,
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
            auth: &auth,
        });
    assert!(skipped.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn hook_ports_responses_replay_cached_tool_calls_to_the_counter() {
    let cache = responses_cache();
    let auth = key_auth("sk-test");
    let definition = serde_json::from_str::<CacheValue>(
        r#"{"id":"call-1","type":"function","function":{"name":"lookup","arguments":"{\"query\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}"}}"#,
    )
    .expect("the cached tool call fixture parses");
    caller_tool_calls(&cache, false, Some(&auth)).set("call-1", definition, Ttl::Absent);
    let ports = ports_with_cache(cache);
    let input = json(r#"[{"type":"function_call_output","call_id":"call-1","output":"result"}]"#);
    let messages = ports
        .responses
        .transform_responses_api_input(&ResponsesInputRequest {
            input: &input,
            instructions: None,
            auth: &auth,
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

#[test]
fn responses_input_reads_only_the_callers_calls() {
    let cache = responses_cache();
    let first = key_auth("sk-first");
    let second = key_auth("sk-second");
    let definition = serde_json::from_str::<CacheValue>(
        r#"{"id":"call-1","type":"function","function":{"name":"lookup","arguments":"{}"}}"#,
    )
    .expect("the cached tool call fixture parses");
    caller_tool_calls(&cache, false, Some(&first)).set("call-1", definition, Ttl::Absent);
    let first_ports = ports_with_cache(Arc::clone(&cache));
    let second_ports = ports_with_cache(cache);
    let input = json(r#"[{"type":"function_call_output","call_id":"call-1","output":"result"}]"#);
    let own = first_ports
        .responses
        .transform_responses_api_input(&ResponsesInputRequest {
            input: &input,
            instructions: None,
            auth: &first,
        });
    assert_eq!(
        own,
        vec![
            json(
                r#"{"role":"assistant","tool_calls":[{"id":"call-1","type":"function","function":{"name":"lookup","arguments":"{}"},"index":0}]}"#
            ),
            json(r#"{"role":"tool","content":"result","tool_call_id":"call-1"}"#),
        ]
    );
    let other = second_ports
        .responses
        .transform_responses_api_input(&ResponsesInputRequest {
            input: &input,
            instructions: None,
            auth: &second,
        });
    assert_eq!(
        other,
        vec![json(
            r#"{"role":"tool","content":"result","tool_call_id":"call-1"}"#
        )]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn hook_ports_input_tokens_count_through_counter() {
    let ports = installed_ports(Arc::new(RouterHandle::default()));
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

#[tokio::test]
async fn indexes_usage_sees_alias_replacements() {
    let handle = Arc::new(RouterHandle::default());
    let memory = LocalMemoryOps::new(1024, wall_clock()).unwrap();
    let settings = DualCacheSettings::from_environment(&BTreeMap::<String, String>::new());
    let ports = LiveRouterPorts {
        views: Arc::new(RouterViews {
            handle: Arc::clone(&handle),
        }),
        counters: Arc::new(DualCache::new(Arc::new(memory), None, settings)),
    };
    ports.get_model_group_usage("chat-alias").await.unwrap_err();
    assert!(handle.install(router_from_config(&router_config(), false)));
    let usage = ports.get_model_group_usage("chat-alias").await.unwrap();
    assert_eq!(usage, ports.get_model_group_usage("chat").await.unwrap());
    let live = handle.get().unwrap();
    let mut next = live.indexes_snapshot();
    Arc::make_mut(&mut next).aliases.insert(
        String::from("chat-alias"),
        AliasTarget::Item {
            model: Some(Json::Text(String::from("chat"))),
            hidden: None,
        },
    );
    *live.indexes.write().unwrap() = next;
    ports.get_model_group_usage("chat-alias").await.unwrap_err();
}
