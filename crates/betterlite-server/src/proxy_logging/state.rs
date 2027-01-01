pub mod alerts;
pub mod callbacks;
mod getters;
pub mod route_hooks;
pub mod values;

use crate::alerting::runtime::AlertRuntime;
use crate::alerting::runtime::error::AlertRuntimeError;
use crate::alerting::runtime::options::RuntimeOptions;
use crate::failure_hook::hook::FailureKey;
use crate::failure_hook::ports::FailureLogging;
use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{ProxyCallback, ProxyCallbackSource};
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::walk::ports::AlertHooks;
use crate::proxy_logging::adapters::builtin::BuiltinHooks;
use crate::proxy_logging::adapters::limiter::legacy::slot::LimiterSlot;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::adapters::{HookParts, RuntimeAlertHooks, assemble_hooks};
use crate::proxy_logging::ports::{
    ProxyHooks, RedisAttachment, RequestStatusWriter, ScheduledAlertTasks,
};
use crate::proxy_logging::startup::StartedFlags;
use crate::proxy_logging::stream_guardrails::StreamParts;
use crate::proxy_logging::translations::registry::ProductionRegistry;
use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::alert_settings::args::RawAlertingArgs;
use betterlite_config::sections::alert_settings::digest::RawAlertTypeConfig;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::hanging_requests::clock::Clock;
use betterlite_models::source::CatalogStore;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_server_ops::hooks::semantic_filter_proxy::SemanticFilterSlot;
use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};
use tokio::sync::OnceCell;
use tokio_util::task::TaskTracker;
pub(crate) enum CallbackEntry {
    Named(String),
    Built(Arc<dyn ProxyCallback>),
}

#[derive(Debug, thiserror::Error)]
pub enum ProxyLoggingError {
    #[error(transparent)]
    Cache(#[from] BackendError),
    #[error(transparent)]
    Alerts(#[from] AlertRuntimeError<TransportError>),
    #[error("the parallel request limiter is already installed")]
    LimiterAlreadyInstalled,
    #[error("the semantic tool filter slot is already installed")]
    SemanticFilterAlreadyInstalled,
}

pub struct ProxyLoggingParts {
    pub runtime: RuntimeOptions,
    pub database_present: bool,
    pub configured_callbacks: Vec<String>,
    pub service_logging: Option<Arc<dyn ProxyCallback>>,
    pub hook_parts: Option<HookParts>,
    pub scheduled_alerts: Option<Arc<dyn ScheduledAlertTasks>>,
    pub redis_attachments: Vec<Arc<dyn RedisAttachment>>,
    pub request_status_writer: Option<Arc<dyn RequestStatusWriter>>,
}

impl ProxyLoggingParts {
    // LiteLLM's __init__ defaults; the caller overrides the fields load_config changes
    #[must_use]
    pub fn new(
        environment: Arc<dyn EnvironmentLookup + Send + Sync>,
        client: ProxiedClient,
        clock: Clock,
        tasks: TaskTracker,
        model_cost: Arc<CatalogStore>,
    ) -> Self {
        let mut runtime = RuntimeOptions::standalone(environment, client, clock, tasks, model_cost);
        // LiteLLM's __init__ leaves alerting None until a config sets it
        runtime.alerting = None;
        Self {
            runtime,
            database_present: false,
            configured_callbacks: Vec::new(),
            service_logging: None,
            hook_parts: None,
            scheduled_alerts: None,
            redis_attachments: Vec::new(),
            request_status_writer: None,
        }
    }
}

// an absent field leaves the stored value alone
#[derive(Default)]
pub struct ProxyLoggingUpdate {
    pub alerting: Option<Vec<AlertDestination>>,
    pub alerting_threshold: Option<f64>,
    pub alert_types: Option<Vec<AlertType>>,
    pub alerting_args: Option<RawAlertingArgs>,
    pub alert_to_webhook_url: Option<BTreeMap<AlertType, RawWebhookUrl>>,
    pub alert_type_config: Option<BTreeMap<AlertType, RawAlertTypeConfig>>,
    pub redis_cache: Option<Arc<RedisCache>>,
}

pub struct FailureCall<'call> {
    pub request_data: &'call mut JsonMap,
    pub error: &'call ProxyHookError,
    pub auth: &'call UserAPIKeyAuth,
    pub key: FailureKey,
    pub error_type: Option<ProxyErrorTypes>,
    pub route: Option<&'call str>,
    pub traceback: Option<&'call str>,
    pub logging: Option<Arc<dyn FailureLogging>>,
}

pub(crate) struct Core {
    user_api_key_cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    premium_user: bool,
    internal_usage_cache: Arc<DualCache<LocalMemoryOps>>,
    slack_alerting: Arc<AlertRuntime>,
    // the tracker the hanging request checks run on, kept for the hook parts startup installs later
    tasks: TaskTracker,
    pub(crate) capability_cache: Arc<CallbackCache>,
    // ProxyLogging::new's literal sits in getters.rs, so the registry ProxyLogging keeps lives on its core
    pub(crate) translations: OnceCell<Arc<ProductionRegistry>>,
    // the list callbacks() last answered, for the sync hook ports that cannot await the held guardrails
    pub(crate) listed: RwLock<Arc<[Arc<dyn ProxyCallback>]>>,
    // the startup port's slot, which Shared lists and the database reload rebuilds
    pub(crate) semantic_filter: OnceCell<Arc<SemanticFilterSlot>>,
}

impl Core {
    fn build(
        user_api_key_cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
        premium_user: bool,
        mut runtime: RuntimeOptions,
    ) -> Result<Self, ProxyLoggingError> {
        let internal_usage_cache = getters::usage_cache(Arc::clone(&runtime.clock))?;
        runtime.cache = Some(Arc::clone(&internal_usage_cache));
        Ok(Self {
            user_api_key_cache,
            premium_user,
            internal_usage_cache,
            tasks: runtime.tasks.clone(),
            slack_alerting: Arc::new(AlertRuntime::new(runtime)?),
            capability_cache: Arc::new(CallbackCache::default()),
            translations: OnceCell::new(),
            listed: RwLock::new(Arc::from(Vec::new())),
            semantic_filter: OnceCell::new(),
        })
    }

    // the pre-call hook's hanging request check over ProxyLogging's own SlackAlerting runtime
    fn alert_hooks(&self) -> Arc<dyn AlertHooks> {
        Arc::new(RuntimeAlertHooks {
            runtime: Arc::clone(&self.slack_alerting),
            tasks: self.tasks.clone(),
        })
    }
}

// getters.rs holds ProxyLogging's one inherent impl, which multiple_inherent_impl keeps single
#[must_use]
pub fn listed_callbacks(logging: &ProxyLogging) -> Arc<[Arc<dyn ProxyCallback>]> {
    Arc::clone(
        &logging
            .core
            .listed
            .read()
            .unwrap_or_else(PoisonError::into_inner),
    )
}

// ProxyLogging::new's assembly for the parts startup builds once the router, the held guardrails and the alerts exist
pub fn install_hook_parts(logging: &ProxyLogging, parts: HookParts) {
    let live = assemble_hooks(
        parts,
        Arc::clone(&logging.core.capability_cache),
        logging.core.alert_hooks(),
    );
    // install_limiter hands its endpoint hook to the pre-call hook it found, and this one replaces that hook
    if let Some(limiter) = logging.limiter.get() {
        live.pre_call
            .set_endpoint_pre_call_hook(Arc::clone(&limiter.callbacks.endpoint_hook));
    }
    logging
        .pre_call
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .replace(Arc::clone(&live.pre_call));
    callbacks::install_hooks_service(logging, Arc::new(live));
}

pub struct ProxyLogging {
    pub(crate) core: Core,
    pub(crate) callbacks: RwLock<Vec<CallbackEntry>>,
    guardrail_sources: RwLock<Vec<Arc<dyn ProxyCallbackSource>>>,
    proxy_callback_sources: RwLock<Vec<Arc<dyn ProxyCallbackSource>>>,
    pub(crate) proxy_hook_mapping: RwLock<BTreeMap<String, Arc<dyn ProxyCallback>>>,
    pub(crate) builtin_hooks: OnceCell<BuiltinHooks>,
    pub(crate) service_logging: Option<Arc<dyn ProxyCallback>>,
    hooks: RwLock<Option<Arc<dyn ProxyHooks>>>,
    pub(crate) pre_call: RwLock<Option<Arc<PreCallHook>>>,
    pub(crate) limiter: LimiterSlot,
    // the dynamic v3 limiter's stashes, here so a stream's disconnect release can drop the one its call claimed
    pub(crate) dynamic_stashes: Arc<RequestStashes>,
    pub(crate) alert_logger_handles: RwLock<Option<alerts::AlertLoggers>>,
    pub(crate) alert_loggers: RwLock<alerts::AlertLoggers>,
    pub(crate) scheduled_alerts: Option<Arc<dyn ScheduledAlertTasks>>,
    pub(crate) redis_attachments: Vec<Arc<dyn RedisAttachment>>,
    pub(crate) request_status_writer: RwLock<Option<Arc<dyn RequestStatusWriter>>>,
    pub(crate) database_present: bool,
    pub(crate) started: StartedFlags,
    pub(crate) stream_parts: OnceCell<StreamParts>,
}

// the runner hands over the lifespan port's slot once, before Shared lists it; proxy_logging::tests::wiring::the_semantic_filter_slot_installs_once_and_keeps_the_first sits outside B138's mutants filter
#[cfg_attr(test, mutants::skip)]
pub fn install_semantic_filter(
    logging: &ProxyLogging,
    slot: Arc<SemanticFilterSlot>,
) -> Result<(), ProxyLoggingError> {
    logging
        .core
        .semantic_filter
        .set(slot)
        .map_err(|_installed| ProxyLoggingError::SemanticFilterAlreadyInstalled)
}

#[cfg_attr(test, mutants::skip)]
#[must_use]
// ast-grep-ignore: no-one-line-functions - the database reload in the betterlite crate reads the slot through this getter
pub fn installed_semantic_filter(logging: &ProxyLogging) -> Option<&Arc<SemanticFilterSlot>> {
    logging.core.semantic_filter.get()
}
