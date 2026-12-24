use std::sync::{Arc, Mutex as StdMutex};

use betterlite_auth::rejection_provider::{DeploymentSnapshot, ProviderResolution};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::dynamic_rate_limit_health;
use betterlite_config::sections::rate_limiter_settings::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_enqueued_refund::EnqueuedTokenRefund;
use betterlite_core::api::batch_enqueued_reserve::BatchEnqueuedTokenSettings;
// ast-grep-ignore: no-long-names
use betterlite_rate_limit::atomic_counter::lua_script::CHECK_AND_INCREMENT_BY_N_SCRIPT as CHECK_SCRIPT;
use betterlite_rate_limit::concurrency_gauges::ConcurrencyGauges;
use betterlite_rate_limit::concurrency_gauges::cache::GaugeCache;
use betterlite_rate_limit::concurrency_gauges::lua_scripts::{
    PARALLEL_ACQUIRE_SCRIPT, PARALLEL_COUNT_SCRIPT, PARALLEL_RELEASE_SCRIPT,
};
use betterlite_rate_limit::fail_closed::FailClosedPolicy;
use betterlite_rate_limit::identity_descriptors::agent_registry::AgentPolicyRegistry;
use betterlite_rate_limit::limiter_assembly::RateLimiterAssembly;
use betterlite_rate_limit::limiter_records::{
    LimiterClock, ModelGroupResolver, TagRateLimitResolver,
};
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_rate_limit::rate_limit_window_store::batch_counter_read_script::BATCH_COUNTER_READ_SCRIPT;
use betterlite_rate_limit::rate_limit_window_store::batch_rate_limiter_script::BATCH_RATE_LIMITER_SCRIPT;
use betterlite_rate_limit::rate_limit_window_store::{CounterCache, CounterScript, WindowStore};
use betterlite_rate_limit::request_scopes::deployment_health::DeploymentHealthSource;
use betterlite_rate_limit::token_adjustments::scripts::TOKEN_INCREMENT_SCRIPT;
// ast-grep-ignore: no-long-names
use betterlite_rate_limit::token_adjustments::scripts::WINDOW_GUARDED_TOKEN_INCREMENT_SCRIPT as GUARDED_SCRIPT;
use betterlite_rate_limit::token_adjustments::store::{TokenAdjustments, UsageIncrements};
use betterlite_rate_limit::token_estimation::services::{
    GenAiTranslation, InputTokenCounter, ResponsesInput,
};
use betterlite_rate_limit::windowed_admission::{UuidSlotIds, WindowedAdmission};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::task::TaskTracker;

use crate::proxy_logging::adapters::limiter::shared::SharedModelGroups;
use crate::proxy_logging::v3_limiter::batch::install::install_batch_limiter;
use crate::proxy_logging::v3_limiter::batch::ports::files::ProviderFileRuntime;
use crate::proxy_logging::v3_limiter::caches::{UsageBatchTokenStore, UsageCachePorts};
use crate::proxy_logging::v3_limiter::scripts::{
    BatchScripts, POP_RESERVATION_SCRIPT, REFUND_ENQUEUED_TOKENS_SCRIPT,
    RESERVE_ENQUEUED_TOKENS_SCRIPT, SAVE_RESERVATION_SCRIPT, SystemLimiterClock, script_registrar,
};

pub mod batch;
pub mod caches;
pub mod hook_ports;
pub mod owned;
pub mod scripts;
mod tests;

pub struct HookPorts {
    pub agents: Arc<dyn AgentPolicyRegistry>,
    pub health: Arc<dyn DeploymentHealthSource>,
    pub tags: Arc<dyn TagRateLimitResolver>,
    pub translation: Arc<dyn GenAiTranslation>,
    pub responses: Arc<dyn ResponsesInput>,
    pub input_tokens: Arc<dyn InputTokenCounter>,
    pub native: Arc<dyn ProviderResolution>,
    pub router: Option<Arc<dyn DeploymentSnapshot>>,
    pub model_groups: Arc<dyn ModelGroupResolver>,
}

pub struct V3LimiterInputs {
    pub settings: Settings,
    pub health_settings: dynamic_rate_limit_health::Settings,
    pub usage_cache: Arc<DualCache<LocalMemoryOps>>,
    pub tasks: Arc<TaskTracker>,
    pub ports: HookPorts,
}

pub struct V3Limiter {
    pub hook: Arc<RateLimitPreCallHook>,
    pub batch_store: Arc<dyn BatchEnqueuedTokenStore>,
}

#[must_use]
pub fn v3_limiter(inputs: V3LimiterInputs) -> V3Limiter {
    let (hook, batch_shared) = build_limiter(inputs);
    let batch_store = install_batch_limiter(&hook, batch_shared, None);
    V3Limiter { hook, batch_store }
}

#[must_use]
pub fn v3_limiter_with_runtime(inputs: V3LimiterInputs, runtime: ProviderFileRuntime) -> V3Limiter {
    let (hook, batch_shared) = build_limiter(inputs);
    let batch_store = install_batch_limiter(&hook, batch_shared, Some(runtime));
    V3Limiter { hook, batch_store }
}

fn build_limiter(inputs: V3LimiterInputs) -> (Arc<RateLimitPreCallHook>, batch::BatchShared) {
    let V3LimiterInputs {
        settings,
        health_settings,
        usage_cache,
        tasks,
        ports,
    } = inputs;
    let model_groups = Arc::clone(&ports.model_groups);
    let (assembly, batch_shared) = build_assembly(settings, usage_cache, model_groups);
    let hook = build_hook(
        assembly,
        ports,
        tasks,
        health_settings.error_threshold_per_minute,
    );
    (hook, batch_shared)
}

fn build_assembly(
    settings: Settings,
    usage_cache: Arc<DualCache<LocalMemoryOps>>,
    model_groups: Arc<dyn ModelGroupResolver>,
) -> (Arc<RateLimiterAssembly>, batch::BatchShared) {
    let scripts = ScriptSet::new(&usage_cache);
    let batch_shared = batch::BatchShared::new(Arc::clone(&usage_cache), &scripts);
    let stores = build_stores(Arc::clone(&usage_cache), &scripts);
    let clock: Arc<dyn LimiterClock> = Arc::new(SystemLimiterClock);
    let limits = build_limits(
        settings,
        stores.gauge,
        Arc::clone(&stores.windows),
        &clock,
        &scripts,
    );
    let assembly = Arc::new(RateLimiterAssembly {
        settings,
        clock,
        fail_closed: limits.gauges.fail_closed,
        windows: Arc::clone(&stores.windows),
        check_and_increment_script: scripts.check_increment.as_ref().map(Arc::clone),
        gauges: limits.gauges,
        admission: limits.admission,
        adjustments: stores.adjustments,
        model_groups: Box::new(SharedModelGroups(model_groups)),
        batch_limiter: StdMutex::new(None),
    });
    (assembly, batch_shared)
}

struct CacheStores {
    gauge: Arc<dyn GaugeCache>,
    windows: Arc<WindowStore>,
    adjustments: Arc<TokenAdjustments>,
}

fn build_stores(cache: Arc<DualCache<LocalMemoryOps>>, scripts: &ScriptSet) -> CacheStores {
    let shared = Arc::new(UsageCachePorts { cache });
    let counter: Arc<dyn CounterCache> = Arc::<UsageCachePorts>::clone(&shared);
    let gauge: Arc<dyn GaugeCache> = Arc::<UsageCachePorts>::clone(&shared);
    let usage: Arc<dyn UsageIncrements> = Arc::<UsageCachePorts>::clone(&shared);
    let windows = Arc::new(WindowStore {
        cache: Arc::clone(&counter),
        rate_limiter_script: scripts.rate_limiter.as_ref().map(Arc::clone),
        counter_read_script: scripts.counter_read.as_ref().map(Arc::clone),
        request_batch: None,
        check_and_increment_lock: AsyncMutex::new(()),
    });
    let adjustments = Arc::new(TokenAdjustments {
        windows: Arc::clone(&windows),
        usage,
        post_call_batch: None,
        token_increment_script: scripts.token_increment.as_ref().map(Arc::clone),
        guarded_token_script: scripts.guarded_token.as_ref().map(Arc::clone),
    });
    CacheStores {
        gauge,
        windows,
        adjustments,
    }
}

struct ParallelLimits {
    gauges: Arc<ConcurrencyGauges>,
    admission: Arc<WindowedAdmission>,
}

fn build_limits(
    settings: Settings,
    cache: Arc<dyn GaugeCache>,
    windows: Arc<WindowStore>,
    clock: &Arc<dyn LimiterClock>,
    scripts: &ScriptSet,
) -> ParallelLimits {
    let fail_closed = FailClosedPolicy {
        enabled: settings.fail_closed,
    };
    let gauges = Arc::new(ConcurrencyGauges {
        cache,
        clock: Arc::clone(clock),
        acquire_script: scripts.acquire.as_ref().map(Arc::clone),
        release_script: scripts.release.as_ref().map(Arc::clone),
        count_script: scripts.count.as_ref().map(Arc::clone),
        release_batch: None,
        fail_closed,
        check_and_increment_lock: AsyncMutex::new(()),
    });
    let admission = Arc::new(WindowedAdmission {
        window_size: settings.window_size,
        clock: Arc::clone(clock),
        fail_closed,
        windows,
        refund_script: scripts.guarded_token.as_ref().map(Arc::clone),
        gauges: Arc::clone(&gauges),
        slot_ids: Arc::new(UuidSlotIds),
    });
    ParallelLimits { gauges, admission }
}

fn build_batch_store(shared: &mut batch::BatchShared) -> Arc<dyn BatchEnqueuedTokenStore> {
    let service = EnqueuedTokenRefund {
        clock: Arc::clone(&shared.monotonic),
        scripts: shared.store_scripts.take(),
        store: Arc::clone(&shared.local_store),
        owner: shared.owner.clone(),
        settings: BatchEnqueuedTokenSettings::default(),
        limits: ApiLimits::default(),
    };
    Arc::new(UsageBatchTokenStore { service })
}

fn build_hook(
    assembly: Arc<RateLimiterAssembly>,
    ports: HookPorts,
    tasks: Arc<TaskTracker>,
    error_threshold_per_minute: i64,
) -> Arc<RateLimitPreCallHook> {
    let hook = RateLimitPreCallHook {
        assembly,
        model_groups: ports.model_groups,
        agents: ports.agents,
        health: ports.health,
        error_threshold_per_minute,
        tags: ports.tags,
        translation: ports.translation,
        responses: ports.responses,
        input_tokens: ports.input_tokens,
        native: ports.native,
        router: ports.router,
        tasks,
    };
    Arc::new(hook)
}

struct ScriptSet {
    rate_limiter: Option<Arc<dyn CounterScript>>,
    counter_read: Option<Arc<dyn CounterScript>>,
    token_increment: Option<Arc<dyn CounterScript>>,
    check_increment: Option<Arc<dyn CounterScript>>,
    guarded_token: Option<Arc<dyn CounterScript>>,
    acquire: Option<Arc<dyn CounterScript>>,
    release: Option<Arc<dyn CounterScript>>,
    count: Option<Arc<dyn CounterScript>>,
    batch_save: Option<Arc<dyn CounterScript>>,
    batch_pop: Option<Arc<dyn CounterScript>>,
    batch_refund: Option<Arc<dyn CounterScript>>,
    batch_reserve: Option<Arc<dyn CounterScript>>,
}

impl ScriptSet {
    fn new(cache: &DualCache<LocalMemoryOps>) -> Self {
        let register = script_registrar(cache);
        Self {
            rate_limiter: register(BATCH_RATE_LIMITER_SCRIPT),
            counter_read: register(BATCH_COUNTER_READ_SCRIPT),
            token_increment: register(TOKEN_INCREMENT_SCRIPT),
            check_increment: register(CHECK_SCRIPT),
            guarded_token: register(GUARDED_SCRIPT),
            acquire: register(PARALLEL_ACQUIRE_SCRIPT),
            release: register(PARALLEL_RELEASE_SCRIPT),
            count: register(PARALLEL_COUNT_SCRIPT),
            batch_save: register(SAVE_RESERVATION_SCRIPT),
            batch_pop: register(POP_RESERVATION_SCRIPT),
            batch_refund: register(REFUND_ENQUEUED_TOKENS_SCRIPT),
            batch_reserve: register(RESERVE_ENQUEUED_TOKENS_SCRIPT),
        }
    }

    fn batch_scripts(&self) -> Option<BatchScripts> {
        Some(BatchScripts {
            save: Arc::clone(self.batch_save.as_ref()?),
            pop: Arc::clone(self.batch_pop.as_ref()?),
            refund: Arc::clone(self.batch_refund.as_ref()?),
            reserve: Arc::clone(self.batch_reserve.as_ref()?),
        })
    }
}
