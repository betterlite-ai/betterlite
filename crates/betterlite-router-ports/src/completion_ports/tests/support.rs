use std::collections::{BTreeMap, VecDeque};
use std::future::ready;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::RouterSettings as ConfigSettings;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::seams::CompactionArm;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::cooldown_policy::direct::{SetCooldown, SetCooldownFuture};
use betterlite_router::cooldown_policy::service::CooldownCall;
use betterlite_router::deployment_clients::clients::CachedClients;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::retry_policy::backoff::BackoffSettings;
use betterlite_router::retry_policy::policy::RetryPolicies;
use betterlite_router::router_compaction::armings::Armings;
use betterlite_router::router_compaction::port::SummaryDispatch;
use betterlite_router::router_core::pipeline::pre_routing::{CallContext, PreRoutingHook};
use betterlite_router::router_core::services::{CoolingDeploymentsFuture, RouteServices};
use betterlite_router::router_observations::counter::{CounterError, CounterSink, Increment};
use betterlite_router::router_predicates::params::{ParamSupport, ResolvedProvider};
use betterlite_router::routing_timeouts::global::GlobalRequestTimeout;
use betterlite_router::routing_timeouts::plan::{
    RouterTimeoutSources, RouterTimeouts, resolve_router_timeouts,
};
use betterlite_router::routing_timeouts::seconds::Seconds as TimeoutSeconds;
use betterlite_router::static_eligibility::optional::{DeploymentPreCallCheck, PreCallError};
use betterlite_router::static_eligibility::tokens::{TokenCountError, TokenCounter, TokenLimits};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater};
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::ports::{DeploymentClients, FallbackRuns, Routing};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError, SyncAnswer, SyncAttempt,
};
use betterlite_sdk::router_completion::{RouterCompletion, RouterCompletionParts, RouterSettings};
use betterlite_sdk::silent_experiment::SilentExperiments;
use betterlite_tokenizer::count::request::Message;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use serde_json::Number;
use tokio::runtime::Handle;
use tokio::time::Instant;

use crate::completion_ports::api_base::RuntimeApiBase;
use crate::completion_ports::clients::{ClientsAdapter, ClientsConfig};
use crate::completion_ports::compaction::CompactionAdapter;
use crate::completion_ports::compaction::error::CompactionPortError;
use crate::completion_ports::compaction::summary::RouterSummary;
use crate::completion_ports::fallbacks::{FallbacksAdapter, FallbacksConfig};
use crate::completion_ports::metrics::MetricsAdapter;
use crate::completion_ports::prompts::{PromptCompiler, PromptsAdapter};
use crate::completion_ports::reasoning::ReasoningAdapter;
use crate::completion_ports::routing::{RoutingAdapter, RoutingConfig, ToolCallViews};
use crate::completion_ports::scheduler::{SchedulerAdapter, SchedulerConfig};
use crate::completion_ports::stamps::StampsAdapter;
use crate::completion_ports::streams::{StreamHelpersAdapter, StreamsAdapter};
use crate::completion_ports::sync_bridge::ThreadBridge;
use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::{CallSource, NoRouter, RouterSource};

pub(crate) const COOLDOWN: Seconds = Seconds(7.0_f64);

pub(crate) fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

pub(crate) fn chat_request(model: &str) -> RequestMap {
    let message = JsonObject::from([
        (String::from("role"), text("user")),
        (String::from("content"), text("hi")),
    ]);
    RequestMap::from([
        (String::from("model"), text(model)),
        (
            String::from("messages"),
            Json::List(vec![Json::Object(message)]),
        ),
    ])
}

pub(crate) fn entry(group: &str, id: &str, model: &str) -> ModelEntry {
    ModelEntry {
        model_name: group.to_owned(),
        litellm_params: JsonObject::from([
            (String::from("model"), text(model)),
            (String::from("api_key"), text("sk-test")),
        ]),
        model_info: JsonObject::from([(String::from("id"), text(id))]),
        extra: JsonObject::new(),
    }
}

// The parts one router case builds from: its deployments, then the settings a case changes.
pub(crate) fn parts(entries: Vec<ModelEntry>) -> RouterParts {
    RouterParts {
        entries,
        generated_ids: Vec::new(),
        settings: ConfigSettings::default(),
        model_group_alias: IndexMap::new(),
        routing_groups: None,
        search_tools: Vec::new(),
        cache_responses: false,
        environment: BTreeMap::new(),
        construction: RouterConstruction::default(),
        timezones: TimeZoneDatabase::from_env(),
    }
}

// Two deployments of one model group, the shape every adapter case routes over.
pub(crate) fn two_deployments() -> Arc<ProxyRouter> {
    let entries = vec![
        entry("chat", "dep-a", "openai/gpt-4o"),
        entry("chat", "dep-b", "openai/gpt-4o-mini"),
    ];
    Arc::new(ProxyRouter::build(parts(entries)).unwrap())
}

// The chat group plus a backup group, the shape every fallback case walks.
pub(crate) fn with_backup() -> Arc<ProxyRouter> {
    let entries = vec![
        entry("chat", "dep-a", "openai/gpt-4o"),
        entry("chat", "dep-b", "openai/gpt-4o-mini"),
        entry("backup", "dep-c", "openai/gpt-4.1"),
    ];
    Arc::new(ProxyRouter::build(parts(entries)).unwrap())
}

// a group named like a provider model, next to the chat deployment whose litellm model it is
pub(crate) fn named_like_a_model() -> Arc<ProxyRouter> {
    let entries = vec![
        entry("openai/gpt-4o", "dep-z", "openai/gpt-4.1-mini"),
        entry("chat", "dep-a", "openai/gpt-4o"),
    ];
    Arc::new(ProxyRouter::build(parts(entries)).unwrap())
}

// a router whose pre-routing hook sends every call to the provider-named group with a pinned output ceiling
pub(crate) struct PinsTier(pub(crate) Option<&'static str>);

#[async_trait]
impl PreRoutingHook for PinsTier {
    async fn pre_route(
        &self,
        _call: HookCall<'_>,
        _arm: Option<&dyn CompactionArm>,
        context: CallContext<'_>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        assert_eq!(context.caller.and_then(team_id), self.0);
        Ok(Some(PreRoutingResponse {
            model: String::from("openai/gpt-4o"),
            messages: None,
            routing_decision: None,
            session_affinity_ttl_seconds: None,
            litellm_params: Some(JsonObject::from([(
                String::from("max_tokens"),
                Json::Number(Number::from(64_u8)),
            )])),
        }))
    }
}

impl RouteServices for PinsTier {
    fn pre_routing(&self) -> Option<&dyn PreRoutingHook> {
        Some(self)
    }
}

pub(crate) struct Absent;

impl RouterSource for Absent {
    fn current(&self) -> Result<Arc<ProxyRouter>, NoRouter> {
        Err(NoRouter)
    }
}

pub(crate) struct Services;

impl RouteServices for Services {}

// Every candidate is cooling down; the list the no-deployment error reads names only the given ids.
pub(crate) struct Cooling(pub Vec<String>);

impl RouteServices for Cooling {
    fn cooldown_list(&self) -> Vec<String> {
        self.0.clone()
    }

    fn cooling_deployments<'read>(
        &'read self,
        model_ids: &'read [String],
    ) -> CoolingDeploymentsFuture<'read> {
        Box::pin(ready(model_ids.to_vec()))
    }
}

pub(crate) struct Unlimited;

impl TokenLimits for Unlimited {
    fn max_input_tokens(&self, _spec: &DeploymentSpec, _model: &str) -> Option<usize> {
        None
    }
}

pub(crate) struct Unknown;

impl ParamSupport for Unknown {
    fn is_authenticating_provider(&self, _model: &str, _provider: Option<&str>) -> bool {
        false
    }

    fn resolve_provider(&self, _model: &str, _provider: Option<&str>) -> Option<ResolvedProvider> {
        None
    }

    fn supported_openai_params(
        &self,
        _model: &str,
        _provider: &str,
        _base_model: Option<&str>,
    ) -> Option<Vec<String>> {
        None
    }
}

// update_response_metadata, whose keys no completion_ports test reads
pub(crate) struct Unstamped;

#[async_trait]
impl ResponseMetadataUpdater for Unstamped {
    async fn update(&self, _hidden: Option<&mut JsonObject>, _update: MetadataUpdate<'_>) {}
}

pub(crate) struct Uncounted;

#[async_trait]
impl TokenCounter for Uncounted {
    async fn count_messages(
        &self,
        _messages: &[Message],
        _tools: &[Json],
    ) -> Result<usize, TokenCountError> {
        Ok(0)
    }
}

pub(crate) struct OneCache(pub Arc<DualLocalCache>);

pub(crate) fn cache() -> Arc<DualLocalCache> {
    Arc::new(DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap())
}

impl ToolCallViews for OneCache {
    fn view(&self, _caller: Option<&UserAPIKeyAuth>) -> Arc<DualLocalCache> {
        Arc::clone(&self.0)
    }
}

#[derive(Default)]
pub(crate) struct Cooldowns(pub Mutex<Vec<(String, Option<Seconds>)>>);

impl SetCooldown for Cooldowns {
    fn set_cooldown_deployments<'call>(
        &'call self,
        _lookup: &CatalogLookup<'_>,
        call: &'call CooldownCall<'_>,
    ) -> SetCooldownFuture<'call> {
        lock(&self.0).push((call.deployment_id.to_owned(), call.time_to_cooldown));
        Box::pin(async { Ok(true) })
    }
}

// A deployment over its rpm, as the router's usage checks answer one.
pub(crate) struct OverLimit;

#[async_trait]
impl DeploymentPreCallCheck for OverLimit {
    fn check(&self, deployment: &DeploymentSpec, _: &RequestMap) -> Result<(), PreCallError> {
        Err(PreCallError::RateLimited {
            deployment_id: deployment.id().unwrap_or_default().to_owned(),
            status: 429,
        })
    }

    async fn async_check(
        &self,
        deployment: &DeploymentSpec,
        request: &RequestMap,
    ) -> Result<(), PreCallError> {
        self.check(deployment, request)
    }
}

pub(crate) fn routing_config(
    checks: Vec<Arc<dyn DeploymentPreCallCheck>>,
    cooldown: Arc<dyn SetCooldown>,
) -> RoutingConfig {
    RoutingConfig {
        clock: Box::new(|| Clock.now().to_utc()),
        services: Arc::new(Services),
        limits: Arc::new(Unlimited),
        params: Arc::new(Unknown),
        strategy: RoutingStrategy::SimpleShuffle,
        enable_pre_call_checks: true,
        drop_params: false,
        checks,
        cooldown,
        cooldown_time: COOLDOWN,
        content_policy_fallbacks: Json::Null,
        fallback_groups: Vec::new(),
        tool_calls: Arc::new(OneCache(cache())),
        tokens: Arc::new(Uncounted),
    }
}

pub(crate) fn compaction_adapter(
    source: Arc<dyn RouterSource>,
    tokens: Arc<dyn TokenCounter + Send + Sync>,
    armings: Armings,
    summary: Arc<dyn SummaryDispatch<Error = CompactionPortError>>,
) -> CompactionAdapter {
    CompactionAdapter {
        source,
        tool_calls: Arc::new(OneCache(cache())),
        tokens,
        armings: Arc::new(armings),
        turn_off_message_logging: false,
        enable_pre_call_checks: false,
        summary,
    }
}

pub(crate) fn server_error() -> ErrorClass {
    ErrorClass::InternalServer(Box::new(ErrorContext {
        message: String::from("the deployment is down"),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }))
}

#[derive(Default)]
pub(crate) struct Counters(pub Mutex<Vec<String>>);

impl CounterSink for Counters {
    fn increment(&self, key: &str, _value: i64, _ttl: Duration) -> Result<(), CounterError> {
        lock(&self.0).push(key.to_owned());
        Ok(())
    }

    fn increment_pipeline(&self, increments: &[Increment]) -> Result<(), CounterError> {
        let keys = increments.iter().map(|item| item.key.clone());
        lock(&self.0).extend(keys);
        Ok(())
    }

    fn read(&self, _key: &str) -> Option<i64> {
        None
    }

    fn write(&self, key: &str, _value: i64, _ttl: Option<Duration>) {
        lock(&self.0).push(key.to_owned());
    }
}

pub(crate) struct Clock;

impl WrapperClock for Clock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00").unwrap()
    }

    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }
}

#[derive(Default)]
pub(crate) struct Target {
    pub seen: Mutex<Vec<RequestMap>>,
    pub answers: Mutex<VecDeque<Result<CallOutcome, CallError>>>,
}

#[async_trait]
impl CallTarget for Target {
    fn name(&self) -> &'static str {
        "_acompletion"
    }

    async fn call(
        &self,
        request: RequestMap,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        lock(&self.seen).push(request);
        let queued = lock(&self.answers).pop_front();
        queued.unwrap_or_else(|| Ok(CallOutcome::Response(text("answered"))))
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.call(request, logging).await
    }
}

// A fallback walk that records the request it was handed and answers without calling the attempt.
#[derive(Default)]
pub(crate) struct Walks(pub Mutex<Vec<RequestMap>>);

#[async_trait]
impl FallbackRuns for Walks {
    fn update(&self, _model: &str, _request: &mut RequestMap) -> Result<(), RouterError> {
        Ok(())
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        _attempt: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        lock(&self.0).push(run.request);
        Ok(AsyncAnswer::Response(Box::new(text("walked"))))
    }

    async fn run_sync(
        &self,
        _run: Box<FallbackRun>,
        _attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        Err(RouterError::from("the prompt factory has no blocking leg"))
    }
}

// With no router override the global setting supplies the deadline for both kinds of walk.
pub(crate) fn router_timeouts() -> RouterTimeouts {
    let global = GlobalRequestTimeout {
        seconds: TimeoutSeconds(600.0_f64),
        explicitly_set: true,
    };
    resolve_router_timeouts(&RouterTimeoutSources::default(), global)
}

// B310's walk with one retry and no backoff, so a failed pick moves straight to the next deployment.
pub(crate) fn fallbacks_adapter(router: Arc<ProxyRouter>) -> FallbacksAdapter {
    cooled_walk(router, Arc::new(Services))
}

pub(crate) fn seeded_calls() -> CallSource {
    CallSource {
        clock: Box::new(Instant::now),
        random: Box::new(|| StdRng::seed_from_u64(42)),
    }
}

pub(crate) fn cooled_walk(
    router: Arc<ProxyRouter>,
    services: Arc<dyn RouteServices>,
) -> FallbacksAdapter {
    FallbacksAdapter {
        source: Arc::new(router),
        config: Arc::new(FallbacksConfig {
            calls: seeded_calls(),
            policies: RetryPolicies::default(),
            num_retries: 1,
            backoff: BackoffSettings {
                initial_retry_delay: 0.0_f64,
                max_retry_delay: 0.0_f64,
                jitter: 0.0_f64,
                min_timeout: 0.0_f64,
            },
            timeouts: router_timeouts(),
            max_fallbacks: 5,
            access: None,
            budget: None,
            services,
            observers: Vec::new(),
        }),
    }
}

// B303's cached clients over one router source, with the given default max_parallel_requests.
pub(crate) fn clients_over(source: Arc<dyn RouterSource>, limit: Option<i64>) -> ClientsAdapter {
    ClientsAdapter {
        source,
        config: Arc::new(ClientsConfig {
            clients: Arc::new(CachedClients::new(
                Duration::from_secs(3600),
                Arc::new(|| SystemTime::UNIX_EPOCH),
            )),
            default_max_parallel_requests: limit,
        }),
    }
}

// A RouterCompletion over the adapters of one router, with the given target, walk and prompt compiler.
pub(crate) fn completion(
    router: Arc<ProxyRouter>,
    target: Arc<Target>,
    fallbacks: Arc<dyn FallbackRuns>,
    compiler: Arc<dyn PromptCompiler>,
) -> RouterCompletion {
    let source: Arc<dyn RouterSource> = Arc::new(router);
    let scheduler = SchedulerAdapter {
        source: Arc::clone(&source),
        config: Arc::new(SchedulerConfig {
            scheduler: None,
            timeouts: router_timeouts(),
        }),
    };
    let routing: Arc<dyn Routing> = Arc::new(RoutingAdapter {
        source: Arc::clone(&source),
        config: Arc::new(routing_config(Vec::new(), Arc::new(Cooldowns::default()))),
    });
    let clients: Arc<dyn DeploymentClients> = Arc::new(clients_over(Arc::clone(&source), None));
    let compaction = compaction_adapter(
        Arc::clone(&source),
        Arc::new(Uncounted),
        Armings::default(),
        Arc::new(RouterSummary::default()),
    );
    let prompts = PromptsAdapter {
        source,
        routing,
        clients,
        compiler,
    };
    let parts = completion_parts(prompts, target, fallbacks, scheduler, compaction);
    RouterCompletion {
        parts: Arc::new(parts),
        settings: Arc::new(RouterSettings::default()),
        counters: Arc::new(Mutex::new(BTreeMap::new())),
    }
}

fn completion_parts(
    prompts: PromptsAdapter,
    caller: Arc<dyn CallTarget>,
    fallbacks: Arc<dyn FallbackRuns>,
    scheduler: SchedulerAdapter,
    compaction: CompactionAdapter,
) -> RouterCompletionParts {
    let (source, runtime) = (&prompts.source, Handle::current());
    RouterCompletionParts {
        api_base: Arc::new(RuntimeApiBase::bundled()),
        routing: Arc::clone(&prompts.routing),
        stamps: Arc::new(StampsAdapter {
            source: Arc::clone(source),
        }),
        helpers: Arc::new(StreamHelpersAdapter {
            source: Arc::clone(source),
        }),
        streams: Arc::new(StreamsAdapter {
            source: Arc::clone(source),
            fallbacks: Arc::clone(&fallbacks),
        }),
        fallbacks,
        reasoning: Arc::new(ReasoningAdapter {
            source: Arc::clone(source),
            params: Arc::new(Unknown),
        }),
        compaction: Arc::new(compaction),
        scheduler: Arc::new(scheduler),
        metrics: Arc::new(MetricsAdapter {
            source: Arc::clone(source),
            counters: Arc::new(Counters::default()),
        }),
        clients: Arc::clone(&prompts.clients),
        prompts: Arc::new(prompts),
        silent: SilentExperiments {
            runtime: runtime.clone(),
        },
        clock: Arc::new(Clock),
        metadata: Arc::new(Unstamped),
        bridge: Arc::new(ThreadBridge { runtime }),
        async_target: Arc::clone(&caller),
        sync_target: caller,
    }
}
