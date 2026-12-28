#![cfg(test)]

mod budget_stage;
mod health_filter;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_core::message_utilities::prompt_cache_checks::PromptCacheSettings;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::CatalogStore;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::cache_accounting::dialect::ModelFacts;
use betterlite_prompts::cache_defaults::CacheFacts;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::cooldown_decisions::failure::{ErrorStatus, FailureClass, FailureFacts};
use betterlite_router::cooldown_policy::service::{CooldownAttempt, CooldownSource};
use betterlite_router::deployment_affinity::FilterRequest;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::types::{Authority, CandidateView};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use betterlite_router::prompt_affinity::service::{InjectionDefaults, TokenGate};
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::pipeline::{self, Resolved, StrategyRoute};
use betterlite_router::router_core::route::{RouteContext, RoutePolicy, RouteRequest};
use betterlite_router::router_core::services::{DEFAULT_MIN_COOLDOWN, RouteServices};
use betterlite_router::router_predicates::params::{ParamSupport, ResolvedProvider};
use betterlite_router::routing_read_batch::{RequestReads, RoutingReadBatch};
use betterlite_router::routing_state_store::test_support::FakeRedis;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::static_eligibility::rpm::{RpmCounts, RpmUsage};
use betterlite_router::static_eligibility::tokens::TokenLimits;
use betterlite_router::strategy_dispatch::groups::{RoutingGroups, RoutingScope};
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::strategy_dispatch::types::StrategyOverride;
use betterlite_router::usage_routing::window::{Counts, UsageWindows, WindowError};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::{FallbackRun, Selection};
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks as _};
use rand::SeedableRng as _;
use rand::rngs::StdRng;

use super::{RouteInputs, RouterServices, route};
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::cooldown_selection::{cool, weighted_walk};
use crate::app::inference::router_completion::tests::{chat_request, install_router, state_from};
use crate::proxy_router::handle::RouterHandle;
use crate::routing::io_token_limits::Runtime;
use crate::routing::prompt_affinity::PromptAffinityInputs;
use crate::routing::routing_state::RoutingState;

const COOLDOWN_CONFIG: &str = "model_list:
  - model_name: g
    litellm_params: {model: openai/gpt-4o}
    model_info: {id: dep-1}
  - model_name: g
    litellm_params: {model: openai/gpt-4o-mini}
    model_info: {id: dep-2}
router_settings:
  allowed_fails: 0
  cooldown_time: 7
";

const RULES: &str = "fallback_generalizations:\n  rules:\n    - pattern: \"^acme-\"\n      model_info:\n        litellm_provider: acme\n    - pattern: \"^acme-\"\n      model_info:\n        supports_vision: true\n";

struct OpenView;

impl CandidateView for OpenView {
    fn routing_group(&self, _: &str, _: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        None
    }

    fn filter_access_groups(
        &self,
        _: &str,
        deployments: Vec<DeploymentSpec>,
        _: Option<&str>,
    ) -> Vec<DeploymentSpec> {
        deployments
    }

    fn filter_reserved(
        &self,
        deployments: Vec<DeploymentSpec>,
        _: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        Ok(deployments)
    }

    fn default_fallback(&self) -> Option<String> {
        None
    }

    fn inferred_provider(&self, _: &str) -> Option<String> {
        None
    }
}

struct NoLimits;

impl TokenLimits for NoLimits {
    fn max_input_tokens(&self, _spec: &DeploymentSpec, _model: &str) -> Option<usize> {
        None
    }
}

struct NoParams;

impl ParamSupport for NoParams {
    fn is_authenticating_provider(&self, _model: &str, _custom_llm_provider: Option<&str>) -> bool {
        false
    }

    fn resolve_provider(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Option<ResolvedProvider> {
        None
    }

    fn supported_openai_params(
        &self,
        _model: &str,
        _custom_llm_provider: &str,
        _base_model: Option<&str>,
    ) -> Option<Vec<String>> {
        None
    }
}

fn config(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

struct AllowAll;

#[async_trait]
impl TokenGate for AllowAll {
    async fn meets_minimum(&self, _model: &str, _messages: &[Json], _minimum: Option<u64>) -> bool {
        true
    }
}

struct NoFacts;

impl ModelFacts for NoFacts {
    fn cache_breakpoint_flag(&self, _model: &str) -> Option<bool> {
        None
    }

    fn provider(&self, _model: &str) -> Option<String> {
        None
    }
}

impl CacheFacts for NoFacts {
    fn supports_prompt_caching(&self, _model: &str, _provider: &str) -> bool {
        false
    }
}

// the prompt caching check is off in these configs, so it never reads these inputs
fn prompt_inputs() -> PromptAffinityInputs<LocalMemoryOps> {
    let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(|| 0.0_f64);
    let memory = LocalMemoryOps::new(1024, clock).unwrap();
    PromptAffinityInputs {
        cache: Arc::new(DualCache::new(
            Arc::new(memory),
            None,
            DualCacheSettings {
                default_in_memory_ttl: None,
                default_redis_ttl: None,
                batch_cache_expiry: None,
                max_redis_batch_cache_size: 1000,
                redis_delete_chunk_size: 1000,
            },
        )),
        gate: Arc::new(AllowAll),
        facts: Arc::new(NoFacts),
        catalog: Arc::new(ModelCatalog::parse(b"{}", UnknownFields::Warn).unwrap()),
        settings: PromptCacheSettings::default(),
        defaults: InjectionDefaults::default(),
    }
}

fn router_services(checks: &[&str]) -> RouterServices {
    let joined = checks.join(", ");
    let source =
        format!("model_list: []\nrouter_settings:\n  optional_pre_call_checks: [{joined}]\n");
    RouterServices::from_config(&config(&source), prompt_inputs()).unwrap()
}

fn caller_kwargs() -> Object {
    serde_json::from_str(r#"{"metadata": {"user_api_key_hash": "key"}}"#).unwrap()
}

fn spec(model: &str) -> DeploymentSpec {
    spec_with_id(model, "dep-1")
}

fn spec_with_id(model: &str, id: &str) -> DeploymentSpec {
    let mut params = JsonObject::new();
    params.insert(String::from("model"), Json::Text(model.to_owned()));
    let mut info = JsonObject::new();
    info.insert(String::from("id"), Json::Text(id.to_owned()));
    DeploymentSpec::new(
        String::from("g"),
        params,
        info,
        JsonObject::new(),
        String::new,
    )
    .unwrap()
}

fn catalog(deployment: &DeploymentSpec) -> DeploymentCatalog {
    let mut index = DeploymentCatalog::default();
    index.model_names.insert(deployment.model_name.clone());
    index.index_patterns(deployment).unwrap();
    index.push(deployment.clone());
    index
}

fn request(facts: &RequestFacts) -> RouteRequest<'_> {
    RouteRequest {
        model: "g",
        facts,
        authority: Authority::default(),
        environment: None,
        specific_deployment: false,
        affinity: None,
        excluded_deployment_ids: &[],
        retry_skipped_deployment_ids: &[],
        scoped_weights: None,
    }
}

fn inputs<'route>(
    request: &'route RouteRequest<'route>,
    limits: &'route (dyn TokenLimits + Sync),
    params: &'route (dyn ParamSupport + Sync),
) -> RouteInputs<'route> {
    RouteInputs {
        request,
        limits,
        params,
        policy: RoutePolicy::default(),
        clients: None,
        catalog: None,
    }
}

fn strategy_route<'route>(
    dispatch: &'route mut StrategyDispatch,
    groups: &'route RoutingGroups,
    shadowing: &'route BTreeSet<String>,
) -> StrategyRoute<'route> {
    StrategyRoute {
        dispatch,
        override_strategy: StrategyOverride::Absent,
        scope: RoutingScope { groups, shadowing },
    }
}

fn prepare_route<'route>(
    services: &'route dyn RouteServices,
    inputs: RouteInputs<'route>,
    resolver: &CatalogResolver<'_>,
    routing: &mut StrategyRoute<'route>,
) -> Result<Resolved, RoutingError> {
    let context = RouteContext {
        request: inputs.request,
        services,
        limits: inputs.limits,
        params: inputs.params,
        policy: inputs.policy,
        clients: inputs.clients,
        catalog: None,
    };
    pipeline::prepare(resolver, &context, routing)
}

async fn selected(config: &Config, model: &str) -> DeploymentSpec {
    let state = RoutingState::new(config, Arc::new(CatalogStore::bundled()));
    selected_via(&state.services(), model, None).await
}

// one route through the given services, with the request arguments the caller carries
async fn selected_via(
    services: &dyn RouteServices,
    model: &str,
    kwargs: Option<&Object>,
) -> DeploymentSpec {
    let facts = RequestFacts::default();
    let request = request(&facts);
    let (limits, params) = (NoLimits, NoParams);
    let mut inputs = inputs(&request, &limits, &params);
    inputs.policy.prompt.request_kwargs = kwargs;
    let mut dispatch = StrategyDispatch::new(RoutingStrategy::SimpleShuffle, None).unwrap();
    // the catalog view is not Sync, so its borrow ends before the route's await
    let prepared = {
        let deployment = spec(model);
        let index = catalog(&deployment);
        let aliases = BTreeMap::new();
        let view = OpenView;
        let resolver = CatalogResolver {
            catalog: &index,
            model_group_alias: &aliases,
            model_alias_map: &aliases,
            view: &view,
        };
        let groups = RoutingGroups::default();
        let shadowing = BTreeSet::new();
        let mut routing = strategy_route(&mut dispatch, &groups, &shadowing);
        prepare_route(services, inputs, &resolver, &mut routing)
    };
    let mut random = StdRng::seed_from_u64(7);
    route(
        services,
        inputs,
        &mut dispatch,
        prepared.unwrap(),
        &mut random,
    )
    .await
    .unwrap()
    .deployment
}

#[tokio::test]
async fn a_configured_rule_fills_the_deployment_the_route_selects() {
    let deployment = selected(&config(RULES), "acme-1").await;
    assert_eq!(
        deployment.model_info.get("litellm_provider"),
        Some(&Json::Text(String::from("acme")))
    );
    assert_eq!(
        deployment.model_info.get("supports_vision"),
        Some(&Json::Bool(true))
    );
}

#[tokio::test]
async fn a_config_without_rules_fills_from_the_shipped_cost_maps_rules() {
    let deployment = selected(&config("model_list: []\n"), "claude-sonnet-4").await;
    assert_eq!(
        deployment.model_info.get("litellm_provider"),
        Some(&Json::Text(String::from("anthropic")))
    );
    assert_eq!(
        deployment.model_info.get("supports_vision"),
        Some(&Json::Bool(true))
    );
}

#[tokio::test]
async fn a_deployment_no_shipped_rule_matches_is_left_alone() {
    let deployment = selected(&config("model_list: []\n"), "acme-1").await;
    assert!(deployment.model_info.get("litellm_provider").is_none());
    assert!(deployment.model_info.get("supports_vision").is_none());
}

// Router.add_optional_pre_call_checks: the services carry the check the config named, and none when it names none
#[test]
fn the_router_services_carry_the_configured_check() {
    assert!(
        router_services(&["deployment_affinity"])
            .deployment_affinity()
            .is_some()
    );
    assert!(router_services(&[]).deployment_affinity().is_none());
}

// async_pre_call_deployment_hook runs after the route selected, so the caller's next request follows the same deployment
#[tokio::test]
async fn the_route_records_the_selected_deployment_for_the_caller() {
    let services = router_services(&["deployment_affinity"]);
    let kwargs = caller_kwargs();
    let chosen = selected_via(&services, "claude-sonnet-4", Some(&kwargs)).await;
    assert_eq!(chosen.id(), Some("dep-1"));
    let pool = vec![chosen.clone(), spec_with_id("claude-sonnet-4", "dep-2")];
    let filter_kwargs = JsonObject::from([(
        String::from("metadata"),
        Json::Object(JsonObject::from([(
            String::from("user_api_key_hash"),
            Json::Text(String::from("key")),
        )])),
    )]);
    let selected = services
        .deployment_affinity()
        .unwrap()
        .filter_deployments(&FilterRequest {
            model: "g",
            deployments: &pool,
            request_kwargs: Some(&filter_kwargs),
            target_order: None,
        })
        .await
        .unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].id(), Some("dep-1"));
}

// one route over a catalog of the given deployments, returning the chosen deployment
async fn selected_from(
    services: &dyn RouteServices,
    deployments: &[DeploymentSpec],
) -> Result<DeploymentSpec, RoutingError> {
    let facts = RequestFacts::default();
    let request = request(&facts);
    let (limits, params) = (NoLimits, NoParams);
    let inputs = inputs(&request, &limits, &params);
    let mut dispatch = StrategyDispatch::new(RoutingStrategy::SimpleShuffle, None).unwrap();
    // the catalog view is not Sync, so its borrow ends before the route's await
    let prepared = {
        let mut index = DeploymentCatalog::default();
        index.model_names.insert(String::from("g"));
        for deployment in deployments {
            index.index_patterns(deployment).unwrap();
            index.push(deployment.clone());
        }
        let aliases = BTreeMap::new();
        let view = OpenView;
        let resolver = CatalogResolver {
            catalog: &index,
            model_group_alias: &aliases,
            model_alias_map: &aliases,
            view: &view,
        };
        let groups = RoutingGroups::default();
        let shadowing = BTreeSet::new();
        let mut routing = strategy_route(&mut dispatch, &groups, &shadowing);
        prepare_route(services, inputs, &resolver, &mut routing)
    };
    let mut random = StdRng::seed_from_u64(7);
    let chosen = route(services, inputs, &mut dispatch, prepared?, &mut random).await?;
    Ok(chosen.deployment)
}

fn cooldown_runtime(source: &str, install: bool) -> (Runtime, Arc<RouterHandle>, RouterServices) {
    let loaded = config(source);
    let handle = Arc::new(RouterHandle::new(None));
    let runtime = Runtime::new(&loaded, Arc::clone(&handle)).unwrap();
    if install {
        assert!(
            handle
                .install_from_config(&loaded, false, RouterConstruction::default())
                .unwrap()
        );
    }
    let services = RouterServices::from_config(&loaded, prompt_inputs())
        .unwrap()
        .with_cooldowns(Arc::clone(&runtime.cooldowns), Arc::clone(&handle))
        .with_health(Arc::clone(&runtime.health), &loaded);
    (runtime, handle, services)
}

async fn cool_rate_limited(runtime: &Runtime, handle: &RouterHandle) -> bool {
    let failure = FailureFacts {
        class: FailureClass::RateLimit,
        status: ErrorStatus::Code(429),
        advisor_orchestration: false,
        background_response_cost_poll: false,
        wrapped_exception: None,
        caller_timeout: None,
    };
    let attempt = CooldownAttempt {
        deployment_id: "dep-1",
        failure: &failure,
        exception: "rate limited",
        header_retry_after: None,
        requested_model_group: None,
    };
    let cooling = {
        let router = handle.get().unwrap();
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let lookup = router.catalog_queries(&snapshot, &indexes).lookup;
        runtime
            .cooldowns
            .cool_deployment(&lookup, CooldownSource::Callback(&attempt))
    };
    cooling.await.unwrap()
}

#[tokio::test]
async fn a_cooled_deployment_is_dropped_by_the_route_and_named_by_the_cooldown_list() {
    let (runtime, handle, services) = cooldown_runtime(COOLDOWN_CONFIG, true);
    assert!(services.cooldown_list().is_empty());
    assert_eq!(
        services.min_cooldown(&[String::from("dep-1")]).to_bits(),
        7.0_f64.to_bits()
    );
    assert!(cool_rate_limited(&runtime, &handle).await);
    assert_eq!(services.cooldown_list(), vec![String::from("dep-1")]);
    let pool = [
        spec_with_id("gpt-4o", "dep-1"),
        spec_with_id("gpt-4o-mini", "dep-2"),
    ];
    let chosen = selected_from(&services, &pool).await.unwrap();
    assert_eq!(chosen.id(), Some("dep-2"));
    assert_eq!(
        services.min_cooldown(&[String::from("dep-1")]).to_bits(),
        7.0_f64.to_bits()
    );
}

#[tokio::test]
async fn a_cooldown_written_by_the_runtime_reaches_the_shared_store() {
    let redis = FakeRedis::try_start().await.unwrap();
    let mut loaded = config(COOLDOWN_CONFIG);
    loaded.sections.routing_state_store.redis_host = Some("127.0.0.1".to_owned());
    loaded.sections.routing_state_store.redis_port = Some(i64::from(redis.port()));
    let handle = Arc::new(RouterHandle::new(None));
    let runtime = Runtime::new(&loaded, Arc::clone(&handle)).unwrap();
    assert!(
        handle
            .install_from_config(&loaded, false, RouterConstruction::default())
            .unwrap()
    );
    assert!(cool_rate_limited(&runtime, &handle).await);
    assert_eq!(runtime.counters.failures_for_minute("dep-1"), 1);
    let replica = Runtime::new(&loaded, Arc::clone(&handle)).unwrap();
    let mut batch = RoutingReadBatch::default();
    let mut request = RequestReads::default();
    let cooling = replica
        .cooldowns
        .cooling_deployment_ids(&mut batch, &mut request, &[String::from("dep-1")])
        .await
        .unwrap();
    assert_eq!(cooling, vec![String::from("dep-1")]);
}

#[tokio::test]
async fn cooldown_reads_without_a_service_answer_defaults() {
    let services = router_services(&[]);
    assert!(services.cooldown_list().is_empty());
    assert_eq!(
        services.min_cooldown(&[String::from("dep-1")]).to_bits(),
        DEFAULT_MIN_COOLDOWN.to_bits()
    );
    let cooling = services.cooling_deployments(&[String::from("dep-1")]).await;
    assert!(cooling.is_empty());
}

#[tokio::test]
async fn cooldown_reads_over_an_uninstalled_router_answer_none() {
    let (_, _, services) = cooldown_runtime(COOLDOWN_CONFIG, false);
    assert!(services.cooldown_list().is_empty());
}

#[tokio::test]
async fn a_cooldown_read_error_filters_nothing_and_answers_the_router_default() {
    let (_, _, services) = cooldown_runtime(COOLDOWN_CONFIG, false);
    let ids = vec!["a".repeat(2_000)];
    assert!(services.cooling_deployments(&ids).await.is_empty());
    assert_eq!(
        services.min_cooldown(&ids).to_bits(),
        DEFAULT_MIN_COOLDOWN.to_bits()
    );
}

// the whole rpm check sits under `routing_strategy != "usage-based-routing-v2"`, so the services answer none there
#[test]
fn the_router_services_skip_the_rpm_check_under_usage_based_routing_v2() {
    let source = "model_list: []\nrouter_settings:\n  routing_strategy: usage-based-routing-v2\n";
    let skipped = RouterServices::from_config(&config(source), prompt_inputs()).unwrap();
    assert_eq!(skipped.rpm_counts("dep-1", "g"), RpmUsage::Skipped);
    assert_eq!(
        router_services(&[]).rpm_counts("dep-1", "g"),
        RpmUsage::Counted(RpmCounts::default())
    );
}

// the group window is read from the router cache for the model group and the deployment id
#[test]
fn the_router_services_read_the_installed_usage_windows() {
    let windows = Arc::new(AnyMinute(Counts::from([(String::from("dep-1"), 8)])));
    let services = router_services(&[]).with_usage_windows(windows);
    assert_eq!(
        services.rpm_counts("dep-1", "g"),
        RpmUsage::Counted(RpmCounts {
            local: 0,
            window: 8
        })
    );
    assert_eq!(
        services.rpm_counts("dep-2", "g"),
        RpmUsage::Counted(RpmCounts::default())
    );
}

// a window store that holds the same counts whatever minute the clock is in
struct AnyMinute(Counts);

impl UsageWindows for AnyMinute {
    fn read(&self, _key: &str) -> Result<Option<Counts>, WindowError> {
        Ok(Some(self.0.clone()))
    }

    fn write(&self, _key: &str, _counts: &Counts, _ttl_seconds: i64) -> Result<(), WindowError> {
        Ok(())
    }
}

#[tokio::test]
async fn indexes_route_an_alias_added_to_the_running_router() {
    let state = state_from(
        "model_list:
  - model_name: g
    litellm_params: {model: openai/gpt-4o, api_key: sk-test}
    model_info: {id: dep-g}
  - model_name: other
    litellm_params: {model: openai/gpt-4o-mini, api_key: sk-test}
    model_info: {id: dep-other}
",
        &BTreeMap::new(),
    );
    assert!(install_router(&state, false));
    let completion = router_completion(&state).unwrap().completion;
    let routing = &completion.parts.routing;
    let mut call = chat_request();
    call.insert(String::from("model"), Json::Text(String::from("short")));
    let messages = call.get("messages").unwrap();
    let selection = Selection("short", messages, None, &call, None, None);
    routing.select(&selection).await.unwrap_err();
    let router = state.shared.router.get().unwrap();
    let mut replacement = router.indexes_snapshot();
    Arc::make_mut(&mut replacement)
        .aliases
        .insert(String::from("short"), AliasTarget::Name(String::from("g")));
    *router.indexes.write().unwrap() = replacement;
    let chosen = routing.select(&selection).await.unwrap();
    assert_eq!(chosen.model_name, "g");
    assert_eq!(
        chosen.model_info.get("id"),
        Some(&Json::Text(String::from("dep-g")))
    );
}

#[test]
fn indexes_route_services_preserve_startup_flags() {
    let loaded = config(
        "
router_settings:
  enable_weighted_failover: true
  enable_tag_filtering: true
  tag_filtering_match_any: false
  tag_routing_prefix: zone
",
    );
    let services = RouterServices::from_config(&loaded, prompt_inputs()).unwrap();
    let policy = services.tag_policy().unwrap();
    assert_eq!(policy.enable_tag_filtering, Some(true));
    assert_eq!(policy.routing_prefix, "zone");
    assert!(!policy.match_any);
    assert!(services.weighted_failover());
    assert!(!router_services(&[]).weighted_failover());
}

struct Down(AtomicUsize);

#[async_trait]
impl GenericAttempt for Down {
    async fn call(&self, _request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        let class = ErrorClass::InternalServer(Box::new(ErrorContext {
            message: String::from("first deployment failed"),
            model: Some(String::from("chat")),
            provider: None,
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        }));
        let mut error = GenericError::from(class);
        if let GenericError::Failed(failure) = &mut error {
            failure.failed_deployment_id = Some(String::from("dep-one-weighted"));
        }
        Err(error)
    }
}

#[tokio::test]
async fn indexes_generic_weighted_walk_skips_the_only_cooling_alternative() {
    let (state, walk) = weighted_walk();
    let run = || {
        Box::new(FallbackRun {
            request: chat_request(),
            fallbacks: Json::Null,
            context_window_fallbacks: Json::Null,
            content_policy_fallbacks: Json::Null,
            include_fallback_errors: false,
            caller: None,
        })
    };
    let calls = Arc::new(Down(AtomicUsize::new(0)));
    let attempt: Arc<dyn GenericAttempt> = Arc::<Down>::clone(&calls);
    assert!(walk.run(run(), Arc::clone(&attempt)).await.is_err());
    assert_eq!(calls.0.swap(0, Ordering::Relaxed), 2);
    cool(&state, "dep-two-weighted", 30.0_f64).await;
    assert!(walk.run(run(), attempt).await.is_err());
    assert_eq!(calls.0.load(Ordering::Relaxed), 1);
}
