use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use betterlite_auth::auth_cache::AuthCache;
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::sections::alert_settings::types::{AlertType, SlackAlertingArgs};
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::hanging_requests::clock::Clock;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::error::RegistryError;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use tokio::sync::OnceCell;

use crate::alerting::runtime::AlertRuntime;
use crate::guardrails::hook_execution::sensitive_route::SensitiveRouting;
use crate::proxy_logging::adapters::builtin::BuiltinHooks;
use crate::proxy_logging::adapters::limiter::legacy::LegacyLimiter;
use crate::proxy_logging::adapters::limiter::legacy::slot::{InstalledLimiter, LimiterSlot};
use crate::proxy_logging::adapters::limiter::release::V3Release;
use crate::proxy_logging::adapters::skills::SkillsHook;
use crate::proxy_logging::adapters::{LimiterHookSet, RuntimeAlertHooks, limiter, live_hooks};
use crate::proxy_logging::ports::LimiterReleasePort;
use crate::proxy_logging::startup::StartedFlags;
use crate::proxy_logging::state::alerts;
use crate::proxy_logging::state::{
    CallbackEntry, Core, ProxyLogging, ProxyLoggingError, ProxyLoggingParts,
};

// LiteLLM's InternalUsageCache ping: a Redis-backed usage counter is re-read every second
const USAGE_CACHE_TTL_SECONDS: f64 = 1.0;
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

pub(super) fn usage_cache(clock: Clock) -> Result<Arc<DualCache<LocalMemoryOps>>, BackendError> {
    Ok(Arc::new(DualCache::new(
        Arc::new(LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, clock)?),
        None,
        DualCacheSettings {
            default_in_memory_ttl: Some(USAGE_CACHE_TTL_SECONDS),
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
    )))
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
        let live = live_hooks(
            parts.hook_parts.take(),
            Arc::clone(&core.capability_cache),
            alerts,
        );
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
            service_logging: parts.service_logging,
            hooks: RwLock::new(live.hooks),
            pre_call: RwLock::new(live.pre_call),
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
        self.builtin_hooks.get()?.skills.as_ref().map(Arc::clone)
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10341 reads the installed routing object through this getter
    pub fn sensitive_routing(&self) -> Option<Arc<dyn SensitiveRouting>> {
        self.builtin_hooks.get()?.sensitive_routing()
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
    #[must_use]
    pub fn parallel_limiter(&self) -> LimiterReleasePort<V3Release> {
        self.limiter
            .get()
            .map_or_else(LimiterReleasePort::older, |installed| {
                LimiterReleasePort::v3(installed.callbacks.release.clone())
            })
    }
}
