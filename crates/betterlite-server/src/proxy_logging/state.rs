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
use crate::guardrails::hook_execution::sensitive_route::SensitiveRouting;
use crate::guardrails::pre_call_hook::PreCallHook;
#[cfg(test)]
use crate::proxy_logging::adapters::BuiltinProxyHook;
use crate::proxy_logging::adapters::ProxyLoggingParts as PartsDefinition;
use crate::proxy_logging::adapters::builtin::BuiltinHooks;
use crate::proxy_logging::adapters::limiter::legacy::LegacyLimiter;
use crate::proxy_logging::adapters::limiter::legacy::slot::{InstalledLimiter, LimiterSlot};
use crate::proxy_logging::adapters::limiter::release::V3Release;
use crate::proxy_logging::adapters::skills::SkillsHook;
use crate::proxy_logging::adapters::{
    HookParts, LimiterHookSet, RuntimeAlertHooks, assemble_hooks, limiter,
};
use crate::proxy_logging::ports::{
    LimiterReleasePort, ProxyHooks, RedisAttachment, RequestStatusWriter, ScheduledAlertTasks,
};
use crate::proxy_logging::stream_guardrails::StreamParts;
use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::alert_settings::args::RawAlertingArgs;
use betterlite_config::sections::alert_settings::digest::RawAlertTypeConfig;
use betterlite_config::sections::alert_settings::types::{AlertType, SlackAlertingArgs};
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::error::RegistryError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_redis::redis_cache::RedisCache;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, PoisonError, RwLock};
use tokio::sync::OnceCell;
pub(crate) enum CallbackEntry {
    Named(String),
    Built(Arc<dyn ProxyCallback>),
}

pub type ProxyLoggingParts = PartsDefinition;

#[derive(Debug, thiserror::Error)]
pub enum ProxyLoggingError {
    #[error(transparent)]
    Cache(#[from] BackendError),
    #[error(transparent)]
    Alerts(#[from] AlertRuntimeError<TransportError>),
    #[error("the parallel request limiter is already installed")]
    LimiterAlreadyInstalled,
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

#[derive(Default)]
pub(crate) struct StartedFlags {
    pub(crate) daily_report: AtomicBool,
    pub(crate) hanging_requests: AtomicBool,
    pub(crate) deprecation: AtomicBool,
}

pub(crate) struct Core {
    user_api_key_cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    premium_user: bool,
    internal_usage_cache: Arc<DualCache<LocalMemoryOps>>,
    slack_alerting: Arc<AlertRuntime>,
    pub(crate) capability_cache: Arc<CallbackCache>,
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
            slack_alerting: Arc::new(AlertRuntime::new(runtime)?),
            capability_cache: Arc::new(CallbackCache::default()),
        })
    }
}

pub struct ProxyLogging {
    pub(crate) core: Core,
    pub(crate) callbacks: RwLock<Vec<CallbackEntry>>,
    guardrail_sources: RwLock<Vec<Arc<dyn ProxyCallbackSource>>>,
    proxy_callback_sources: RwLock<Vec<Arc<dyn ProxyCallbackSource>>>,
    pub(crate) proxy_hook_mapping: RwLock<BTreeMap<String, Arc<dyn ProxyCallback>>>,
    pub(crate) builtin_hooks: OnceCell<BuiltinHooks>,
    #[cfg(test)]
    pub(crate) builtin_proxy_hooks: BTreeMap<String, BuiltinProxyHook>,
    pub(crate) service_logging: Option<Arc<dyn ProxyCallback>>,
    hooks: RwLock<Option<Arc<dyn ProxyHooks>>>,
    pub(crate) pre_call: RwLock<Option<Arc<PreCallHook>>>,
    pub(crate) limiter: LimiterSlot,
    pub(crate) alert_logger_handles: RwLock<Option<alerts::AlertLoggers>>,
    pub(crate) alert_loggers: RwLock<alerts::AlertLoggers>,
    pub(crate) scheduled_alerts: Option<Arc<dyn ScheduledAlertTasks>>,
    pub(crate) redis_attachments: Vec<Arc<dyn RedisAttachment>>,
    pub(crate) request_status_writer: RwLock<Option<Arc<dyn RequestStatusWriter>>>,
    pub(crate) database_present: bool,
    pub(crate) started: StartedFlags,
    pub(crate) stream_parts: OnceCell<StreamParts>,
}

impl ProxyLogging {
    pub fn new(
        user_api_key_cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
        premium_user: bool,
        mut parts: ProxyLoggingParts,
    ) -> Result<Self, ProxyLoggingError> {
        let tasks = parts.runtime.tasks.clone();
        let core = Core::build(user_api_key_cache, premium_user, parts.runtime)?;
        let runtime = Arc::clone(&core.slack_alerting);
        let alerts = Arc::new(RuntimeAlertHooks { runtime, tasks });
        let mut pre_call = None;
        let hooks: Option<Arc<dyn ProxyHooks>> = if let Some(hook_set) = parts.hook_parts.take() {
            let cache = Arc::clone(&core.capability_cache);
            let live = assemble_hooks(hook_set, cache, alerts);
            pre_call = Some(Arc::clone(&live.pre_call));
            Some(Arc::new(live))
        } else {
            None
        };
        let callbacks = parts
            .configured_callbacks
            .into_iter()
            .map(CallbackEntry::Named)
            .collect();
        Ok(Self {
            core,
            callbacks: RwLock::new(callbacks),
            guardrail_sources: RwLock::new(Vec::new()),
            proxy_callback_sources: RwLock::new(Vec::new()),
            proxy_hook_mapping: RwLock::new(BTreeMap::new()),
            builtin_hooks: OnceCell::new(),
            #[cfg(test)]
            builtin_proxy_hooks: BTreeMap::new(),
            service_logging: parts.service_logging,
            hooks: RwLock::new(hooks),
            pre_call: RwLock::new(pre_call),
            limiter: LimiterSlot {
                inner: OnceCell::new(),
            },
            alert_logger_handles: RwLock::new(None),
            alert_loggers: RwLock::new(alerts::AlertLoggers::default()),
            scheduled_alerts: parts.scheduled_alerts,
            redis_attachments: parts.redis_attachments,
            request_status_writer: RwLock::new(parts.request_status_writer),
            database_present: parts.database_present,
            started: StartedFlags::default(),
            stream_parts: OnceCell::new(),
        })
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8656 reads the usage cache through this getter
    pub fn internal_usage_cache(&self) -> Arc<DualCache<LocalMemoryOps>> {
        Arc::clone(&self.core.internal_usage_cache)
    }
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - LiteLLM keeps call_details['user_api_key_cache'] readable
    pub fn user_api_key_cache(&self) -> Arc<AuthCache<DualCache<LocalMemoryOps>>> {
        Arc::clone(&self.core.user_api_key_cache)
    }
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - LiteLLM keeps the premium-user flag readable
    pub const fn premium_user(&self) -> bool {
        self.core.premium_user
    }
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8656 reads the SlackAlerting value through this getter
    pub fn slack_alerting(&self) -> Arc<AlertRuntime> {
        Arc::clone(&self.core.slack_alerting)
    }
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8656 reads the alerting destinations through this getter
    pub fn alerting(&self) -> Option<Vec<AlertDestination>> {
        self.core.slack_alerting.snapshot().settings.alerting
    }
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8656 reads the alert types through this getter
    pub fn alert_types(&self) -> Vec<AlertType> {
        self.core.slack_alerting.snapshot().settings.alert_types
    }
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8656 reads the alerting args through this getter
    pub fn alerting_args(&self) -> SlackAlertingArgs {
        self.core.slack_alerting.snapshot().settings.alerting_args
    }
    pub fn install_limiter(
        &self,
        set: LimiterHookSet<RateLimitPreCallHook>,
    ) -> Result<(), ProxyLoggingError> {
        let endpoint = Arc::clone(&set.callbacks.endpoint_hook);
        self.limiter
            .inner
            .set(InstalledLimiter::V3(set))
            .map_err(ProxyLoggingError::from)?;
        let installed_pre_call_hook = {
            let pre_call_guard = self.pre_call.read().unwrap_or_else(PoisonError::into_inner);
            pre_call_guard.as_ref().map(Arc::clone)
        };
        if let Some(hook) = installed_pre_call_hook {
            hook.set_endpoint_pre_call_hook(endpoint);
        }
        Ok(())
    }
    pub fn install_legacy_limiter(&self, limiter: LegacyLimiter) -> Result<(), ProxyLoggingError> {
        self.limiter
            .inner
            .set(InstalledLimiter::Legacy(limiter))
            .map_err(ProxyLoggingError::from)
    }
    pub fn register_limiter_loggers(&self, registry: &mut CallbackRegistry) {
        if let Some(loggers) = self.limiter.loggers() {
            limiter::register_phased_loggers(registry, loggers);
        }
    }
    // ast-grep-ignore: no-one-line-functions - B8742 installs the built hooks with this call
    pub fn install_builtin_hooks(&self, hooks: BuiltinHooks) -> Result<(), RegistryError> {
        hooks.install_into(&self.builtin_hooks)
    }
    // ast-grep-ignore: no-one-line-functions - B8742 registers the hook loggers with this call
    pub fn register_builtin_loggers(&self, registry: &mut CallbackRegistry) {
        BuiltinHooks::register_installed(self.builtin_hooks.get(), registry);
    }
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B9825 reads the installed skills hook through this getter
    pub fn skills_hook(&self) -> Option<Arc<SkillsHook>> {
        self.builtin_hooks.get().and_then(BuiltinHooks::skills_hook)
    }
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10341 reads the installed routing hook through this getter
    pub fn sensitive_routing(&self) -> Option<Arc<dyn SensitiveRouting>> {
        self.builtin_hooks
            .get()
            .and_then(BuiltinHooks::sensitive_routing)
    }
    #[must_use]
    pub fn parallel_limiter(&self) -> LimiterReleasePort<V3Release> {
        self.limiter
            .get()
            .map_or_else(LimiterReleasePort::older, |installed| {
                LimiterReleasePort::v3(installed.callbacks.release.clone())
            })
    }
}
