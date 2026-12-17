use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, Ordering};

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::callback_settings;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_logging::hanging_requests::clock::Clock;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_redis::redis_cache::RedisCache;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use crate::alerting::runtime::options::RuntimeOptions;
use crate::alerting::runtime::update::RuntimeUpdate;
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::proxy_logging::adapters::limiter::legacy::slot::InstalledLimiter;
use crate::proxy_logging::state::{
    CallbackEntry, ProxyLogging, ProxyLoggingError, ProxyLoggingParts, ProxyLoggingUpdate, values,
};
use crate::router_views::RouterViews;

// LiteLLM's register_callback_loggers takes the whole config so each list keeps its source order
pub fn register_callback_loggers(
    registry: &mut CallbackRegistry,
    settings: &callback_settings::Settings,
) -> Result<(), RegistryError> {
    for (names, list) in [
        (&settings.callbacks, CallbackList::Callbacks),
        (&settings.success_callback, CallbackList::Success),
        (&settings.failure_callback, CallbackList::Failure),
    ] {
        for name in names {
            let vars = settings.callback_settings.get(name).map_or_else(
                IndexMap::<String, String>::new,
                callback_settings::CallbackEntry::exposed_variables,
            );
            registry.register_configured(
                name,
                &vars,
                list,
                FeatureFlags {
                    otel_v2_enabled: false,
                },
            )?;
        }
    }
    Ok(())
}

// litellm's PROXY_HOOKS in its order; the bool marks a prisma_client argument, and autorouter_baseline_cache returns with B342
pub const PROXY_HOOKS: [(&str, bool); 8] = [
    ("parallel_request_limiter", false),
    ("cache_control_check", false),
    ("responses_id_security", false),
    ("litellm_skills", false),
    ("max_iterations_limiter", false),
    ("max_budget_per_session_limiter", false),
    ("sensitive_data_routing", false),
    ("prompt_cache_prediction", false),
];

#[derive(Default)]
pub(crate) struct StartedFlags {
    pub(crate) daily_report: AtomicBool,
    pub(crate) hanging_requests: AtomicBool,
    pub(crate) deprecation: AtomicBool,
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
            service_logging: None,
            hook_parts: None,
            scheduled_alerts: None,
            redis_attachments: Vec::new(),
            request_status_writer: None,
        }
    }
}

// LiteLLM's startup_event minus _init_litellm_callbacks, which B8742 calls before the listener opens
pub fn startup_event(
    logging: &ProxyLogging,
    router: Option<Arc<RouterViews>>,
    redis_usage_cache: Option<Arc<RedisCache>>,
) -> Result<(), ProxyLoggingError> {
    logging.slack_alerting().update_values(RuntimeUpdate {
        alerting: None,
        alerting_threshold_seconds: None,
        alert_types: None,
        alerting_args: None,
        alert_type_config: None,
        alert_to_webhook_url: None,
        router,
    })?;
    values::update_values(
        logging,
        ProxyLoggingUpdate {
            alerting: None,
            alerting_threshold: None,
            alert_types: None,
            alerting_args: None,
            alert_to_webhook_url: None,
            alert_type_config: None,
            redis_cache: redis_usage_cache,
        },
    )?;
    let alert_types = logging.alert_types();
    let started = &logging.started;
    if alert_types.contains(&AlertType::DailyReports)
        && !started.daily_report.swap(true, Ordering::SeqCst)
        && let Some(alerts) = &logging.scheduled_alerts
    {
        alerts.start_daily_report();
    }
    if alert_types.contains(&AlertType::LlmRequestsHanging)
        && !started.hanging_requests.swap(true, Ordering::SeqCst)
        && let Some(alerts) = &logging.scheduled_alerts
    {
        alerts.start_hanging_request_check();
    }
    ensure_deprecation_check(logging, logging.alerting().is_some());
    Ok(())
}

// LiteLLM's _ensure_deprecation_check_scheduled, started once either side has alerting on
pub fn ensure_deprecation_check(logging: &ProxyLogging, alerting_configured: bool) {
    let Some(alerts) = &logging.scheduled_alerts else {
        return;
    };
    if !alerting_configured || logging.started.deprecation.swap(true, Ordering::SeqCst) {
        return;
    }
    alerts.start_deprecation_check();
}

pub fn init_callbacks(
    logging: &ProxyLogging,
    hooks: Vec<(String, Arc<dyn ProxyCallback>)>,
) -> Result<(), RegistryError> {
    register_builtin_hooks(logging)?;
    let mut callbacks = logging
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(service_logging) = &logging.service_logging {
        callbacks.push(CallbackEntry::Built(Arc::clone(service_logging)));
    }
    for (name, callback) in hooks {
        let position = callbacks.iter().position(|entry| match entry {
            CallbackEntry::Named(configured) => configured.as_str() == name.as_str(),
            CallbackEntry::Built(_) => false,
        });
        if let Some(entry) = position.and_then(|index| callbacks.get_mut(index)) {
            *entry = CallbackEntry::Built(callback);
        }
    }
    drop(callbacks);
    Ok(())
}

fn installed_limiter_hook(logging: &ProxyLogging) -> Option<Arc<dyn ProxyCallback>> {
    match logging.limiter.inner.get() {
        Some(InstalledLimiter::V3(set)) => Some(Arc::clone(&set.callbacks.proxy_hook)),
        Some(InstalledLimiter::Legacy(limiter)) => Some(Arc::clone(&limiter.proxy_hook)),
        None => None,
    }
}

fn register_builtin_hooks(logging: &ProxyLogging) -> Result<(), RegistryError> {
    let usage_cache = logging.internal_usage_cache();
    for (name, requires_database) in PROXY_HOOKS {
        if requires_database && !logging.database_present {
            tracing::debug!(
                "Skipping proxy hook {}: it requires a database and no prisma client is configured",
                name
            );
            continue;
        }
        let installed = if name == "parallel_request_limiter" {
            installed_limiter_hook(logging)
        } else {
            None
        };
        let callback = if let Some(callback) = installed {
            callback
        } else {
            let Some(builtin) = logging
                .builtin_hooks
                .get()
                .and_then(|hooks| hooks.entries.get(name))
            else {
                return Err(RegistryError::UnavailableAdapter {
                    name: name.to_owned(),
                });
            };
            builtin(&usage_cache)
        };
        logging
            .callbacks
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(CallbackEntry::Built(Arc::clone(&callback)));
        logging
            .proxy_hook_mapping
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_owned(), callback);
    }
    Ok(())
}
