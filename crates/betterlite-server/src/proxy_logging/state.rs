pub mod alerts;
pub mod callbacks;
mod getters;
pub mod route_hooks;
pub mod values;

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};

use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::alert_settings::args::RawAlertingArgs;
use betterlite_config::sections::alert_settings::digest::RawAlertTypeConfig;
use betterlite_config::sections::alert_settings::types::{AlertType, SlackAlertingArgs};
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::hanging_requests::clock::Clock;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redis::redis_cache::RedisCache;
use futures_util::future::BoxFuture;
use tokio_util::task::TaskTracker;

use crate::alerting::runtime::AlertRuntime;
use crate::alerting::runtime::error::AlertRuntimeError;
use crate::alerting::runtime::options::RuntimeOptions;
use crate::failure_hook::hook::FailureKey;
use crate::failure_hook::ports::FailureLogging;
use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{GuardrailCallback, HookOverrides, ProxyCallback};
use crate::proxy_logging::adapters::{
    BuiltinProxyHook, HookParts, RuntimeAlertHooks, assemble_hooks,
};
use crate::proxy_logging::ports::{
    ProxyHooks, RedisAttachment, RequestStatusWriter, ScheduledAlertTasks,
};

pub(crate) enum CallbackEntry {
    Named(String),
    Built(Arc<dyn ProxyCallback>),
}

struct GuardrailOnlyCallback {
    guardrail: Arc<dyn GuardrailCallback>,
}

impl ProxyCallback for GuardrailOnlyCallback {
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }

    fn class_name(&self) -> &str {
        self.guardrail.guardrail_name().unwrap_or("guardrail")
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        Some(self.guardrail.as_ref())
    }
}

// asked on every listing, never cached, so a runtime change shows at once
pub trait GuardrailCallbackSource: Send + Sync {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn GuardrailCallback>>>;
}

pub trait ProxyCallbackSource: Send + Sync {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>>;
}

#[derive(Debug, thiserror::Error)]
pub enum ProxyLoggingError {
    #[error(transparent)]
    Cache(#[from] BackendError),
    #[error(transparent)]
    Alerts(#[from] AlertRuntimeError<TransportError>),
}

pub struct ProxyLoggingParts {
    pub runtime: RuntimeOptions,
    pub database_present: bool,
    pub configured_callbacks: Vec<String>,
    pub builtin_proxy_hooks: BTreeMap<String, BuiltinProxyHook>,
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
    ) -> Self {
        let mut runtime = RuntimeOptions::standalone(environment, client, clock, tasks);
        // LiteLLM's __init__ leaves alerting None until a config sets it
        runtime.alerting = None;
        Self {
            runtime,
            database_present: false,
            configured_callbacks: Vec::new(),
            builtin_proxy_hooks: BTreeMap::new(),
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

#[derive(Default)]
pub(crate) struct StartedFlags {
    pub(crate) daily_report: AtomicBool,
    pub(crate) hanging_requests: AtomicBool,
    pub(crate) deprecation: AtomicBool,
}

struct Core {
    user_api_key_cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    premium_user: bool,
    internal_usage_cache: Arc<DualCache<LocalMemoryOps>>,
    slack_alerting: Arc<AlertRuntime>,
    capability_cache: Arc<CallbackCache>,
}

impl Core {
    fn build(
        user_api_key_cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
        premium_user: bool,
        mut runtime: RuntimeOptions,
    ) -> Result<Self, ProxyLoggingError> {
        let internal_usage_cache = getters::usage_cache(Arc::clone(&runtime.clock))?;
        // SlackAlerting shares ProxyLogging's usage cache, as LiteLLM passes it to the constructor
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
    core: Core,
    pub(crate) callbacks: RwLock<Vec<CallbackEntry>>,
    guardrail_sources: RwLock<Vec<Arc<dyn GuardrailCallbackSource>>>,
    proxy_callback_sources: RwLock<Vec<Arc<dyn ProxyCallbackSource>>>,
    pub(crate) proxy_hook_mapping: RwLock<BTreeMap<String, Arc<dyn ProxyCallback>>>,
    pub(crate) builtin_proxy_hooks: BTreeMap<String, BuiltinProxyHook>,
    pub(crate) service_logging: Option<Arc<dyn ProxyCallback>>,
    hooks: RwLock<Option<Arc<dyn ProxyHooks>>>,
    pub(crate) alert_logger_handles: RwLock<Option<alerts::AlertLoggers>>,
    pub(crate) alert_loggers: RwLock<alerts::AlertLoggers>,
    pub(crate) scheduled_alerts: Option<Arc<dyn ScheduledAlertTasks>>,
    pub(crate) redis_attachments: Vec<Arc<dyn RedisAttachment>>,
    pub(crate) request_status_writer: RwLock<Option<Arc<dyn RequestStatusWriter>>>,
    pub(crate) database_present: bool,
    pub(crate) started: StartedFlags,
}

impl ProxyLogging {
    pub fn new(
        user_api_key_cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
        premium_user: bool,
        mut parts: ProxyLoggingParts,
    ) -> Result<Self, ProxyLoggingError> {
        let tasks = parts.runtime.tasks.clone();
        let core = Core::build(user_api_key_cache, premium_user, parts.runtime)?;
        let alerts = Arc::new(RuntimeAlertHooks {
            runtime: Arc::clone(&core.slack_alerting),
            tasks,
        });
        let hooks: Option<Arc<dyn ProxyHooks>> = if let Some(hook_set) = parts.hook_parts.take() {
            let cache = Arc::clone(&core.capability_cache);
            Some(Arc::new(assemble_hooks(hook_set, cache, alerts)))
        } else {
            None
        };
        Ok(Self {
            core,
            callbacks: RwLock::new(
                parts
                    .configured_callbacks
                    .into_iter()
                    .map(CallbackEntry::Named)
                    .collect(),
            ),
            guardrail_sources: RwLock::new(Vec::new()),
            proxy_callback_sources: RwLock::new(Vec::new()),
            proxy_hook_mapping: RwLock::new(BTreeMap::new()),
            builtin_proxy_hooks: parts.builtin_proxy_hooks,
            service_logging: parts.service_logging,
            hooks: RwLock::new(hooks),
            alert_logger_handles: RwLock::new(None),
            alert_loggers: RwLock::new(alerts::AlertLoggers::default()),
            scheduled_alerts: parts.scheduled_alerts,
            redis_attachments: parts.redis_attachments,
            request_status_writer: RwLock::new(parts.request_status_writer),
            database_present: parts.database_present,
            started: StartedFlags::default(),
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
}
