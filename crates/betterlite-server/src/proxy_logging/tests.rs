#![cfg(test)]

mod unmapped_call_types;
mod wiring;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_cache::{AuthCache, gateway_cache};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::alert_settings::types::{
    AlertType, DEFAULT_ALERT_TYPES, SlackAlertingArgs,
};
use betterlite_config::sections::callback_settings::Settings;
use betterlite_config::types::ProxyTrust;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::hanging_requests::clock::Clock;
use betterlite_logging::prometheus::budget_gauges::lists::BudgetTableSnapshot;
use betterlite_logging::prometheus::budget_lookups::lookups::{
    BudgetLookupError, BudgetLookups, UserLookupOptions,
};
use betterlite_logging::prometheus::budget_lookups::records::{
    CachedEndUser, KeyRecord, OrgRecord, TeamRecord, UserRecord,
};
use betterlite_logging::prometheus_exporter::{PrometheusCollectors, PrometheusExporterSettings};
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_models::source::CatalogStore;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::proxy_logging::adapters::BuiltinProxyHook;
use crate::proxy_logging::adapters::builtin::BuiltinHooks;
use crate::proxy_logging::ports::ScheduledAlertTasks;
use crate::proxy_logging::startup::{self, PROXY_HOOKS, register_callback_loggers};
use crate::proxy_logging::state::alerts::{self, AlertLoggers};
use crate::proxy_logging::state::{
    ProxyLogging, ProxyLoggingParts, ProxyLoggingUpdate, callbacks, values,
};
use crate::proxy_logging::testing::stub_callback;
use betterlite_server_ops::prometheus_hooks::budget::BudgetLookupPort;
use betterlite_server_ops::prometheus_hooks::gauges::budget_gauges;
use betterlite_server_ops::prometheus_hooks::hooks::{PrometheusHookPorts, PrometheusHooks};
use betterlite_server_ops::prometheus_hooks::settings::PrometheusHookSettings;
use betterlite_server_spend::prometheus_remaining_budget::fan_out::RemainingBudgetFanOut;

fn environment() -> Arc<dyn EnvironmentLookup + Send + Sync> {
    Arc::new(BTreeMap::<String, String>::new())
}

fn proxied_client() -> ProxiedClient {
    let policy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
            .expect("the empty environment resolves a proxy policy"),
    );
    ProxiedClient::outbound(&policy).expect("the pooled client builds")
}

fn fixed_clock() -> Clock {
    Arc::new(|| 1_000.0_f64)
}

fn auth_cache() -> Arc<AuthCache<DualCache<LocalMemoryOps>>> {
    let clock = fixed_clock();
    let ordinary = Arc::new(LocalMemoryOps::new(1024_i64, Arc::clone(&clock)).expect("ordinary"));
    let key_objects = Arc::new(LocalMemoryOps::new(1024_i64, clock).expect("key objects"));
    Arc::new(gateway_cache(
        ordinary,
        key_objects,
        None,
        DualCacheSettings {
            default_in_memory_ttl: Some(60.0_f64),
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
        45.0_f64,
    ))
}

fn default_parts() -> ProxyLoggingParts {
    ProxyLoggingParts::new(
        environment(),
        proxied_client(),
        fixed_clock(),
        TaskTracker::new(),
        Arc::new(CatalogStore::bundled()),
    )
}

fn build(parts: ProxyLoggingParts) -> ProxyLogging {
    ProxyLogging::new(auth_cache(), false, parts).expect("the logging value builds")
}

fn alert_loggers(logging: &ProxyLogging) -> AlertLoggers {
    logging
        .alert_loggers
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

const fn alerting_update(
    alerting: Vec<AlertDestination>,
    alert_types: Vec<AlertType>,
) -> ProxyLoggingUpdate {
    ProxyLoggingUpdate {
        alerting: Some(alerting),
        alerting_threshold: None,
        alert_types: Some(alert_types),
        alerting_args: None,
        alert_to_webhook_url: None,
        alert_type_config: None,
        redis_cache: None,
    }
}

fn key() -> UserAPIKeyAuth {
    let fields = BTreeMap::from([("api_key".to_owned(), JsonData::String("sk-test".to_owned()))]);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key builds")
}

#[derive(Default)]
struct ScheduleRecorder {
    daily: AtomicUsize,
    hanging: AtomicUsize,
    deprecation: AtomicUsize,
}

impl ScheduledAlertTasks for ScheduleRecorder {
    fn start_daily_report(&self) {
        self.daily.fetch_add(1, Ordering::SeqCst);
    }

    fn start_hanging_request_check(&self) {
        self.hanging.fetch_add(1, Ordering::SeqCst);
    }

    fn start_deprecation_check(&self) {
        self.deprecation.fetch_add(1, Ordering::SeqCst);
    }
}

struct FakeLogger {
    name: String,
}

impl CallbackLogger for FakeLogger {
    fn callback_name(&self) -> &str {
        &self.name
    }
}

fn fake_logger(name: &str) -> Arc<dyn CallbackLogger> {
    Arc::new(FakeLogger {
        name: name.to_owned(),
    })
}

fn alert_loggers_after(
    alerting: Vec<AlertDestination>,
    alert_types: Vec<AlertType>,
) -> AlertLoggers {
    let logging = build(default_parts());
    alerts::install_alert_loggers(&logging, fake_logger("metrics"), fake_logger("latency"));
    values::update_values(&logging, alerting_update(alerting, alert_types))
        .expect("the alerting update applies");
    alert_loggers(&logging)
}

#[test]
fn starts_with_litellm_defaults() {
    let logging = build(default_parts());
    assert!(logging.alerting().is_none());
    assert_eq!(logging.alert_types(), DEFAULT_ALERT_TYPES.to_vec());
    assert_eq!(logging.alerting_args(), SlackAlertingArgs::default());
    assert!(!logging.premium_user());
    let settings = logging.slack_alerting().snapshot().settings;
    assert_eq!(
        settings.alerting_threshold_seconds.to_bits(),
        300.0_f64.to_bits()
    );
    assert!(settings.alert_to_webhook_url.is_none());
    assert!(Arc::ptr_eq(
        &logging.slack_alerting().snapshot().cache,
        &logging.internal_usage_cache()
    ));
    let usage_cache = logging.internal_usage_cache();
    let ttl = *usage_cache
        .default_in_memory_ttl
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(ttl, Some(1.0_f64));
}

#[tokio::test]
async fn slack_alerting_with_daily_reports_registers_both_loggers() {
    let registered =
        alert_loggers_after(vec![AlertDestination::Slack], vec![AlertType::DailyReports]);
    assert!(registered.metrics.is_some());
    assert!(registered.latency.is_some());
}

#[tokio::test]
async fn ms_teams_with_region_outage_alerts_registers_both_loggers() {
    let registered = alert_loggers_after(
        vec![AlertDestination::MsTeams],
        vec![AlertType::RegionOutageAlerts],
    );
    assert!(registered.metrics.is_some());
    assert!(registered.latency.is_some());
}

#[tokio::test]
async fn slack_alerting_without_digest_alerts_registers_only_the_latency_logger() {
    let registered = alert_loggers_after(
        vec![AlertDestination::Slack],
        vec![AlertType::LlmExceptions],
    );
    assert!(registered.metrics.is_none());
    assert!(registered.latency.is_some());
}

#[tokio::test]
async fn email_alerting_registers_no_loggers() {
    let registered =
        alert_loggers_after(vec![AlertDestination::Email], vec![AlertType::DailyReports]);
    assert!(registered.metrics.is_none());
    assert!(registered.latency.is_none());
}

#[tokio::test]
async fn empty_alerting_registers_no_loggers() {
    let registered = alert_loggers_after(Vec::new(), vec![AlertType::DailyReports]);
    assert!(registered.metrics.is_none());
    assert!(registered.latency.is_none());
}

#[tokio::test]
async fn reloads_keep_the_first_registered_handles() {
    let logging = build(default_parts());
    let metrics = fake_logger("metrics");
    let latency = fake_logger("latency");
    alerts::install_alert_loggers(&logging, Arc::clone(&metrics), Arc::clone(&latency));
    values::update_values(
        &logging,
        alerting_update(vec![AlertDestination::Slack], vec![AlertType::OutageAlerts]),
    )
    .expect("the first update applies");
    alerts::install_alert_loggers(
        &logging,
        fake_logger("metrics_reload"),
        fake_logger("latency_reload"),
    );
    let registered = alert_loggers(&logging);
    assert!(Arc::ptr_eq(
        registered.metrics.as_ref().expect("metrics"),
        &metrics
    ));
    assert!(Arc::ptr_eq(
        registered.latency.as_ref().expect("latency"),
        &latency
    ));
}

#[test]
fn update_values_with_only_alert_types_leaves_the_loggers_unregistered() {
    let logging = build(default_parts());
    alerts::install_alert_loggers(&logging, fake_logger("metrics"), fake_logger("latency"));
    values::update_values(
        &logging,
        ProxyLoggingUpdate {
            alerting: None,
            alerting_threshold: None,
            alert_types: Some(vec![AlertType::DailyReports]),
            alerting_args: None,
            alert_to_webhook_url: None,
            alert_type_config: None,
            redis_cache: None,
        },
    )
    .expect("the update applies");
    let registered = alert_loggers(&logging);
    assert!(registered.metrics.is_none());
    assert!(registered.latency.is_none());
}

#[tokio::test]
async fn startup_event_starts_the_scheduled_tasks_once_each() {
    let schedule = Arc::new(ScheduleRecorder::default());
    let mut parts = default_parts();
    parts.runtime.alerting = Some(vec![AlertDestination::Slack]);
    parts.runtime.alert_types = vec![AlertType::DailyReports, AlertType::LlmRequestsHanging];
    let concrete_port = Arc::clone(&schedule);
    let port: Arc<dyn ScheduledAlertTasks> = concrete_port;
    parts.scheduled_alerts = Some(port);
    let logging = build(parts);
    startup::startup_event(&logging, None, None).expect("the first startup");
    startup::startup_event(&logging, None, None).expect("the second startup");
    assert_eq!(schedule.daily.load(Ordering::SeqCst), 1);
    assert_eq!(schedule.hanging.load(Ordering::SeqCst), 1);
    assert_eq!(schedule.deprecation.load(Ordering::SeqCst), 1);
    values::update_values(
        &logging,
        ProxyLoggingUpdate {
            alerting: Some(vec![AlertDestination::Slack]),
            alerting_threshold: None,
            alert_types: None,
            alerting_args: None,
            alert_to_webhook_url: None,
            alert_type_config: None,
            redis_cache: None,
        },
    )
    .expect("the later update applies");
    assert_eq!(schedule.deprecation.load(Ordering::SeqCst), 1);
}

#[test]
fn startup_event_without_alerting_skips_the_deprecation_check() {
    let schedule = Arc::new(ScheduleRecorder::default());
    let mut parts = default_parts();
    parts.runtime.alert_types = vec![AlertType::DailyReports];
    let concrete_port = Arc::clone(&schedule);
    let port: Arc<dyn ScheduledAlertTasks> = concrete_port;
    parts.scheduled_alerts = Some(port);
    let logging = build(parts);
    startup::startup_event(&logging, None, None).expect("the startup");
    assert_eq!(schedule.daily.load(Ordering::SeqCst), 1);
    assert_eq!(schedule.hanging.load(Ordering::SeqCst), 0);
    assert_eq!(schedule.deprecation.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_first_alerting_update_starts_the_deprecation_check_once() {
    let schedule = Arc::new(ScheduleRecorder::default());
    let mut parts = default_parts();
    let concrete_port = Arc::clone(&schedule);
    let port: Arc<dyn ScheduledAlertTasks> = concrete_port;
    parts.scheduled_alerts = Some(port);
    let logging = build(parts);
    assert!(logging.alerting().is_none());
    values::update_values(
        &logging,
        alerting_update(vec![AlertDestination::Slack], vec![AlertType::DailyReports]),
    )
    .expect("the first alerting update applies");
    assert_eq!(schedule.deprecation.load(Ordering::SeqCst), 1);
    assert_eq!(logging.alerting(), Some(vec![AlertDestination::Slack]));
    values::update_values(
        &logging,
        alerting_update(vec![AlertDestination::Slack], vec![AlertType::DailyReports]),
    )
    .expect("the second alerting update applies");
    assert_eq!(schedule.deprecation.load(Ordering::SeqCst), 1);
}

#[test]
fn a_threshold_update_with_stored_alerting_starts_the_deprecation_check() {
    let schedule = Arc::new(ScheduleRecorder::default());
    let mut parts = default_parts();
    parts.runtime.alerting = Some(vec![AlertDestination::Slack]);
    let concrete_port = Arc::clone(&schedule);
    let port: Arc<dyn ScheduledAlertTasks> = concrete_port;
    parts.scheduled_alerts = Some(port);
    let logging = build(parts);
    values::update_values(
        &logging,
        ProxyLoggingUpdate {
            alerting: None,
            alerting_threshold: Some(120.0_f64),
            alert_types: None,
            alerting_args: None,
            alert_to_webhook_url: None,
            alert_type_config: None,
            redis_cache: None,
        },
    )
    .expect("the threshold update applies");
    assert_eq!(schedule.deprecation.load(Ordering::SeqCst), 1);
}

fn stub_builtin_entries() -> BTreeMap<String, BuiltinProxyHook> {
    PROXY_HOOKS
        .iter()
        .map(|(name, _requires_database)| {
            let label = *name;
            let factory: BuiltinProxyHook = Arc::new(
                move |_: &Arc<DualCache<LocalMemoryOps>>| -> Arc<dyn ProxyCallback> {
                    stub_callback(label)
                },
            );
            ((*name).to_owned(), factory)
        })
        .collect()
}

fn build_with_builtins(parts: ProxyLoggingParts) -> ProxyLogging {
    let logging = build(parts);
    let hooks = BuiltinHooks {
        entries: stub_builtin_entries(),
        loggers: Vec::new(),
        skills: None,
        routing: None,
    };
    logging
        .install_builtin_hooks(hooks)
        .expect("the stub builtin hooks install");
    logging
}

#[tokio::test]
async fn init_callbacks_registers_the_open_source_hooks() {
    let logging = build_with_builtins(default_parts());
    startup::init_callbacks(&logging, Vec::new()).expect("the callbacks initialize");
    assert!(callbacks::get_proxy_hook(&logging, "parallel_request_limiter").is_some());
    assert!(callbacks::get_proxy_hook(&logging, "prompt_cache_prediction").is_some());
    assert!(callbacks::get_proxy_hook(&logging, "autorouter_baseline_cache").is_none());
    assert_eq!(callbacks::callbacks(&logging).await.len(), 8);
}

#[tokio::test]
async fn init_callbacks_registers_the_database_hook_with_a_database() {
    let mut parts = default_parts();
    parts.database_present = true;
    let logging = build_with_builtins(parts);
    startup::init_callbacks(&logging, Vec::new()).expect("the callbacks initialize");
    assert!(callbacks::get_proxy_hook(&logging, "autorouter_baseline_cache").is_some());
    let listed = callbacks::callbacks(&logging).await;
    assert_eq!(listed.len(), 9);
    assert_eq!(
        listed.last().map(|callback| callback.class_name()),
        Some("autorouter_baseline_cache")
    );
}

#[tokio::test]
async fn init_callbacks_replaces_configured_callbacks_in_place() {
    let mut parts = default_parts();
    parts.configured_callbacks = vec!["custom".to_owned(), "otel".to_owned()];
    let logging = build_with_builtins(parts);
    let custom = stub_callback("custom_instance");
    startup::init_callbacks(&logging, vec![("custom".to_owned(), custom)])
        .expect("the callbacks initialize");
    let names: Vec<String> = callbacks::callbacks(&logging)
        .await
        .iter()
        .map(|callback| callback.class_name().to_owned())
        .collect();
    assert_eq!(names.len(), 9);
    assert_eq!(names.first().map(String::as_str), Some("custom_instance"));
    assert_eq!(
        names.get(1).map(String::as_str),
        Some("parallel_request_limiter")
    );
    assert!(!names.iter().any(|name| name == "otel"));
}

#[tokio::test]
async fn init_callbacks_appends_unplaced_hooks() {
    let mut parts = default_parts();
    parts.configured_callbacks = vec!["guard".to_owned()];
    let logging = build_with_builtins(parts);
    let hooks = vec![
        ("guard".to_owned(), stub_callback("guard_placed")),
        ("legacy".to_owned(), stub_callback("legacy_appended")),
        ("guard".to_owned(), stub_callback("guard_appended")),
    ];
    startup::init_callbacks(&logging, hooks).expect("the callbacks initialize");
    let names: Vec<String> = callbacks::callbacks(&logging)
        .await
        .iter()
        .map(|callback| callback.class_name().to_owned())
        .collect();
    assert_eq!(names.len(), 11);
    assert_eq!(names.first().map(String::as_str), Some("guard_placed"));
    assert_eq!(
        names.get(1).map(String::as_str),
        Some("parallel_request_limiter")
    );
    assert_eq!(
        names.get(9..),
        Some(&["legacy_appended".to_owned(), "guard_appended".to_owned()][..])
    );
}

#[tokio::test]
async fn init_callbacks_builds_usage_cache_hooks_from_the_internal_cache() {
    let seen = Arc::new(Mutex::new(None::<Arc<DualCache<LocalMemoryOps>>>));
    let captured = Arc::clone(&seen);
    let factory: BuiltinProxyHook = Arc::new(move |cache: &Arc<DualCache<LocalMemoryOps>>| {
        *captured.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(cache));
        stub_callback("prompt_cache_prediction")
    });
    let mut entries = stub_builtin_entries();
    let _previous = entries.insert("prompt_cache_prediction".to_owned(), factory);
    let logging = build(default_parts());
    logging
        .install_builtin_hooks(BuiltinHooks {
            entries,
            loggers: Vec::new(),
            skills: None,
            routing: None,
        })
        .expect("the stub builtin hooks install");
    startup::init_callbacks(&logging, Vec::new()).expect("the callbacks initialize");
    let observed = seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("the factory was asked");
    assert!(Arc::ptr_eq(&observed, &logging.internal_usage_cache()));
}

struct FakeResolver;

impl LoggerResolver for FakeResolver {
    fn resolve(
        &self,
        name: &str,
        _params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        Ok(Some(fake_logger(name)))
    }
}

fn settings_with(callbacks: &[&str], success: &[&str], failure: &[&str]) -> Settings {
    Settings {
        callbacks: callbacks.iter().map(|name| (*name).to_owned()).collect(),
        success_callback: success.iter().map(|name| (*name).to_owned()).collect(),
        failure_callback: failure.iter().map(|name| (*name).to_owned()).collect(),
        callback_settings: BTreeMap::new(),
        max_callbacks: 100,
    }
}

#[test]
fn register_callback_loggers_puts_each_name_in_its_list_in_order() {
    let mut registry = CallbackRegistry::new(100).with_resolver(Arc::new(FakeResolver));
    let settings = settings_with(&["a", "b"], &["c"], &["d"]);
    register_callback_loggers(&mut registry, &settings).expect("the loggers register");
    let names = |list| {
        registry
            .list_identities(list)
            .iter()
            .map(|identity| identity.class_name.clone())
            .collect::<Vec<String>>()
    };
    assert_eq!(names(CallbackList::Callbacks), vec!["a", "b"]);
    assert_eq!(names(CallbackList::Success), vec!["c"]);
    assert_eq!(names(CallbackList::Failure), vec!["d"]);
}

#[test]
fn register_callback_loggers_stops_on_an_unavailable_name() {
    let mut registry = CallbackRegistry::new(100);
    let settings = settings_with(&["ghost"], &[], &[]);
    let error =
        register_callback_loggers(&mut registry, &settings).expect_err("the name is unavailable");
    let text = error.to_string();
    assert!(text.contains("ghost"));
    let RegistryError::UnavailableAdapter { name } = error else {
        panic!("the error is an unavailable adapter");
    };
    assert_eq!(name, "ghost");
}

struct NoBudgetLookups;

fn lookup_error() -> BudgetLookupError {
    BudgetLookupError {
        message: "unused".to_owned(),
    }
}

#[async_trait]
impl BudgetLookups for NoBudgetLookups {
    fn database_configured(&self) -> bool {
        false
    }

    async fn team_info(&self, _team_id: &str) -> Result<TeamRecord, BudgetLookupError> {
        Err(lookup_error())
    }

    async fn org_info(
        &self,
        _org_id: &str,
        _include_budget_table: bool,
    ) -> Result<Option<OrgRecord>, BudgetLookupError> {
        Err(lookup_error())
    }

    async fn key_info(
        &self,
        _hashed_token: &str,
        _check_cache_only: bool,
    ) -> Result<KeyRecord, BudgetLookupError> {
        Err(lookup_error())
    }

    async fn user_info(
        &self,
        _user_id: &str,
        _options: UserLookupOptions,
    ) -> Result<Option<UserRecord>, BudgetLookupError> {
        Err(lookup_error())
    }

    async fn cached_customer(
        &self,
        _end_user_id: &str,
    ) -> Result<Option<CachedEndUser>, BudgetLookupError> {
        Err(lookup_error())
    }

    async fn default_customer_budget(
        &self,
        _budget_id: &str,
    ) -> Result<Option<BudgetTableSnapshot>, BudgetLookupError> {
        Err(lookup_error())
    }
}

fn prometheus_logger() -> PrometheusHooks {
    let collector_registry = CollectorRegistry::default();
    let settings = PrometheusHookSettings::default();
    let exporter = PrometheusExporterSettings {
        prometheus_metrics_config: Vec::new(),
        prometheus_exclude_metrics: Vec::new(),
        prometheus_exclude_labels: Vec::new(),
        prometheus_latency_buckets: None,
        prometheus_emit_input_sequence_length_label: false,
    };
    let collectors = Arc::new(
        PrometheusCollectors::register(&exporter, &settings.labels, &collector_registry)
            .expect("the collectors register"),
    );
    let lookups: Arc<dyn BudgetLookups> = Arc::new(NoBudgetLookups);
    let port = Arc::new(BudgetLookupPort::new(
        lookups,
        Arc::clone(&collectors),
        settings.labels.clone(),
        settings.limits,
        settings.end_user,
    ));
    let budget = RemainingBudgetFanOut::new(
        Arc::clone(&port),
        Duration::from_secs(1_u64),
        &budget_gauges(collectors.as_ref()),
    );
    PrometheusHooks::new(
        collectors,
        settings,
        PrometheusHookPorts {
            router_usage: None,
            requested_models: None,
            model_cost: Arc::new(CatalogStore::bundled()),
        },
        budget,
        port,
    )
}

#[test]
fn a_registered_prometheus_logger_is_the_registry_failure_counter() {
    let mut registry = CallbackRegistry::new(100);
    let registration = registry.register(
        CallbackIdentity {
            class_name: "PrometheusLogger".to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(Arc::new(prometheus_logger())),
        CallbackList::Callbacks,
    );
    assert_eq!(registration, Registration::Registered);
    assert!(registry.failure_counter().is_some());
}
