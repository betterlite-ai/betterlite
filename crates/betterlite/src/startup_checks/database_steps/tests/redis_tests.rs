use std::collections::BTreeMap;
use std::ptr::addr_eq as same_store;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::types::Config;
use betterlite_logging::logging_service_events::sink::{ServiceEventError, ServiceEventSink};
use betterlite_logging::logging_service_events::types::{
    ServiceEvent as LoggedServiceEvent, ServiceType,
};
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent as HookEvent;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_router::routing_state_store::BreakerClock;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_ops::coord_redis_boot::attach::{
    CLI_SSO_SESSION_TTL_SECONDS, ConfigCacheTarget, UsageAttach, UsageCacheTarget, UsageCaches,
};
use betterlite_server_ops::coord_redis_boot::error::CoordRedisError;
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheWiring;
use betterlite_server_ops::redis_cache_wiring::hooks::CallIdGenerator;
use betterlite_test_ports::refused_port::RefusedPort;
use chrono::{DateTime, FixedOffset, TimeDelta};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{Instant, sleep};

use super::super::{DatabaseStepError, RedisStartup, RedisWiringInputs, build_redis_wiring};
use super::super::{OpenDatabase, open_database};
use super::support::capture_logs;
use super::{CONFIG_TABLE, ConfigDatabase, config_database, load_config};
use super::{environment_map, lifecycle_inputs};
use betterlite_db::database_replica::availability::Availability;

const DEFAULT_TTL: i64 = 120;
const MAJOR_VERSION: u32 = 6;
const BASE_REDIS_YAML: &str = "litellm_settings:\n  default_redis_ttl: 120\n";
const BASE_LOOKUP: [(&str, &str); 1] = [("DEFAULT_REDIS_MAJOR_VERSION", "6")];

#[derive(Debug, Clone, PartialEq)]
enum AttachCall {
    Attached { default_ttl: Option<f64> },
    Replaced,
}

struct Recorded {
    call: AttachCall,
    redis: Arc<RedisCache>,
}

#[derive(Default)]
struct RecordingTarget {
    calls: Mutex<Vec<Recorded>>,
}

impl RecordingTarget {
    fn calls(&self) -> Vec<AttachCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|recorded| recorded.call.clone())
            .collect()
    }

    fn caches(&self) -> Vec<Arc<RedisCache>> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|recorded| Arc::clone(&recorded.redis))
            .collect()
    }

    fn record(&self, call: AttachCall, redis: Arc<RedisCache>) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Recorded { call, redis });
    }
}

impl UsageCacheTarget for RecordingTarget {
    fn attach_redis(&self, redis: Arc<RedisCache>, default_ttl: Option<f64>) {
        self.record(AttachCall::Attached { default_ttl }, redis);
    }
}

impl ConfigCacheTarget for RecordingTarget {
    fn replace_redis(&self, redis: Arc<RedisCache>) {
        self.record(AttachCall::Replaced, redis);
    }
}

#[derive(Default)]
struct RecordingCaches {
    spend: RecordingTarget,
    cli: RecordingTarget,
    config: RecordingTarget,
    auth: RecordingTarget,
}

impl RecordingCaches {
    fn usage(&self) -> UsageCaches<'_> {
        UsageCaches {
            spend_counter: &self.spend,
            cli_sso: &self.cli,
            config: &self.config,
            auth: &self.auth,
        }
    }

    fn all_calls(&self) -> Vec<AttachCall> {
        let mut calls = Vec::new();
        calls.extend(self.spend.calls());
        calls.extend(self.cli.calls());
        calls.extend(self.config.calls());
        calls.extend(self.auth.calls());
        calls
    }
}

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<LoggedServiceEvent>>,
}

impl RecordingSink {
    fn events(&self) -> Vec<LoggedServiceEvent> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ServiceEventSink for RecordingSink {
    fn emit(&self, event: &LoggedServiceEvent) -> Result<(), ServiceEventError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event.clone());
        Ok(())
    }
}

struct FixedClock {
    now: DateTime<FixedOffset>,
}

impl SuccessClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.now
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the cache broke")]
struct Broken;

fn fixed_now() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-01-01T12:34:56+00:00").unwrap()
}

fn success_clock() -> Arc<dyn SuccessClock> {
    Arc::new(FixedClock { now: fixed_now() })
}

fn breaker_clock() -> BreakerClock {
    Arc::new(|| Duration::from_millis(42))
}

fn call_ids() -> CallIdGenerator {
    let next = AtomicUsize::new(0);
    Arc::new(move || {
        let index = next.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        format!("call-{index}")
    })
}

fn client_factory() -> Arc<LiveClientFactory> {
    Arc::new(LiveClientFactory::new(None))
}

fn wiring_with(
    config: &Config,
    sink: Arc<RecordingSink>,
    factory: Arc<LiveClientFactory>,
) -> RedisCacheWiring {
    build_redis_wiring(
        config,
        RedisWiringInputs {
            factory,
            sink,
            success_clock: success_clock(),
            call_ids: call_ids(),
            breaker_clock: breaker_clock(),
        },
    )
    .unwrap()
}

fn wiring_for(config: &Config) -> RedisCacheWiring {
    wiring_with(config, Arc::new(RecordingSink::default()), client_factory())
}

fn hook_event(call_type: &'static str, millis: u64) -> HookEvent {
    HookEvent {
        call_type,
        duration: Duration::from_millis(millis),
        key: None,
    }
}

async fn wait_for<Ready>(sink: &RecordingSink, ready: Ready) -> Vec<LoggedServiceEvent>
where
    Ready: Fn(&[LoggedServiceEvent]) -> bool,
{
    let deadline = Instant::now().checked_add(Duration::from_secs(10)).unwrap();
    loop {
        let events = sink.events();
        if ready(&events) || Instant::now() >= deadline {
            return events;
        }
        sleep(Duration::from_millis(10)).await;
    }
}

fn base_config() -> Config {
    load_config(BASE_REDIS_YAML, &BASE_LOOKUP)
}

fn document_config(general: Option<ConfigObject>, litellm: Option<ConfigObject>) -> Config {
    let mut config = base_config();
    let mut values = ConfigObject::new();
    if let Some(section) = general {
        drop(values.insert("general_settings".to_owned(), ConfigValue::Object(section)));
    }
    if let Some(section) = litellm {
        drop(values.insert("litellm_settings".to_owned(), ConfigValue::Object(section)));
    }
    if !values.is_empty() {
        config.document.values = values;
    }
    config
}

fn select_config(enable_auth: Option<bool>) -> Config {
    let litellm = enable_auth.map(|flag| {
        ConfigObject::from([(
            "enable_redis_auth_cache".to_owned(),
            ConfigValue::Bool(flag),
        )])
    });
    document_config(None, litellm)
}

fn buffer_config(flag: Option<ConfigValue>) -> Config {
    let general =
        flag.map(|value| ConfigObject::from([("use_redis_transaction_buffer".to_owned(), value)]));
    document_config(general, None)
}

fn shared_config() -> Config {
    let general = ConfigObject::from([(
        "use_redis_transaction_buffer".to_owned(),
        ConfigValue::Bool(true),
    )]);
    let litellm = ConfigObject::from([(
        "enable_redis_auth_cache".to_owned(),
        ConfigValue::Bool(false),
    )]);
    document_config(Some(general), Some(litellm))
}

fn invalid_settings_config() -> Config {
    let litellm = ConfigObject::from([(
        "enable_redis_auth_cache".to_owned(),
        ConfigValue::Text(String::from("yes")),
    )]);
    document_config(None, Some(litellm))
}

fn block_json(port: u16) -> String {
    format!(r#"{{"coordination_redis": {{"host": "127.0.0.1", "port": {port}}}}}"#)
}

fn secret_block_json(port: u16, reference: &str) -> String {
    format!(
        r#"{{"coordination_redis": {{"host": "127.0.0.1", "port": {port}, "password": "{reference}"}}}}"#
    )
}

fn port_environment(port: u16) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("REDIS_HOST".to_owned(), "127.0.0.1".to_owned()),
        ("REDIS_PORT".to_owned(), port.to_string()),
        ("REDIS_SOCKET_TIMEOUT".to_owned(), "1.5".to_owned()),
    ])
}

fn live_secrets(env: BTreeMap<String, String>) -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(env)),
    }
}

fn assert_core_attach(caches: &RecordingCaches, ttl: f64) {
    assert_eq!(
        caches.spend.calls(),
        vec![AttachCall::Attached {
            default_ttl: Some(ttl)
        }]
    );
    assert_eq!(
        caches.cli.calls(),
        vec![AttachCall::Attached {
            default_ttl: Some(CLI_SSO_SESSION_TTL_SECONDS)
        }]
    );
    assert_eq!(caches.config.calls(), vec![AttachCall::Replaced]);
}

fn assert_all_share(caches: &RecordingCaches, redis: &Arc<RedisCache>) {
    let mut held = caches.spend.caches();
    held.extend(caches.cli.caches());
    held.extend(caches.config.caches());
    held.extend(caches.auth.caches());
    assert!(!held.is_empty());
    assert!(held.iter().all(|cache| Arc::ptr_eq(cache, redis)));
}

fn assert_wiring_shared(
    cache: &Arc<RedisCache>,
    wiring: &RedisCacheWiring,
    factory: &Arc<LiveClientFactory>,
) {
    assert!(Arc::ptr_eq(&cache.transport.store, &wiring.store));
    assert!(Arc::ptr_eq(&cache.transport.factory, factory));
    assert!(Arc::ptr_eq(&cache.transport.factory, &wiring.factory));
    assert!(Arc::ptr_eq(&cache.hooks, &wiring.hooks));
}

async fn select_saved(
    database: &ConfigDatabase,
    config: &Config,
    wiring: &RedisCacheWiring,
) -> (RecordingCaches, Arc<RedisCache>) {
    let env = BTreeMap::new();
    let resolve = live_secrets(env);
    let caches = RecordingCaches::default();
    let selected = {
        let attach = UsageAttach {
            caches: caches.usage(),
            default_redis_ttl: Some(75.5_f64),
        };
        RedisStartup {
            config,
            secrets: &resolve,
            wiring,
        }
        .select_usage_redis(Some(database.handle.client()), &attach, None)
        .await
        .unwrap()
        .expect("the saved redis builds")
    };
    (caches, selected)
}

async fn build_pair(
    database: &ConfigDatabase,
    config: &Config,
    wiring: &RedisCacheWiring,
    env: &BTreeMap<String, String>,
) -> (Arc<RedisCache>, Arc<RedisCache>) {
    let resolve = live_secrets(env.clone());
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: Some(75.5_f64),
    };
    let startup = RedisStartup {
        config,
        secrets: &resolve,
        wiring,
    };
    let buffer = startup
        .build_buffer_redis(None)
        .await
        .unwrap()
        .expect("buffer redis builds");
    let usage = startup
        .select_usage_redis(
            Some(database.handle.client()),
            &attach,
            Some(Arc::clone(&buffer)),
        )
        .await
        .unwrap()
        .expect("usage redis builds");
    assert!(!Arc::ptr_eq(&usage, &buffer));
    assert_all_share(&caches, &usage);
    (usage, buffer)
}

async fn assert_buffer_skipped(
    flag: Option<ConfigValue>,
    env: &BTreeMap<String, String>,
    wiring: &RedisCacheWiring,
) {
    let config = buffer_config(flag);
    let outcome = RedisStartup {
        config: &config,
        secrets: &live_secrets(env.clone()),
        wiring,
    }
    .build_buffer_redis(None)
    .await
    .unwrap();
    assert!(outcome.is_none());
}

#[test]
fn build_redis_wiring_uses_injected_components() {
    let config = load_config(
        BASE_REDIS_YAML,
        &[
            ("DEFAULT_REDIS_MAJOR_VERSION", "6"),
            ("REDIS_CIRCUIT_BREAKER_ENABLED", "false"),
            ("REDIS_CIRCUIT_BREAKER_FAILURE_THRESHOLD", "3"),
        ],
    );
    let factory = client_factory();
    let wiring = wiring_with(
        &config,
        Arc::new(RecordingSink::default()),
        Arc::clone(&factory),
    );
    assert!(Arc::ptr_eq(&wiring.factory, &factory));
    assert_eq!(wiring.default_ttl, DEFAULT_TTL);
    assert_eq!(wiring.default_major_version, MAJOR_VERSION);
    assert!(!wiring.policy.enabled);
    assert_eq!(wiring.policy.failure_threshold, 3);
    assert_eq!((wiring.clock)(), Duration::from_millis(42));
}

#[tokio::test]
async fn build_redis_wiring_delivers_events_to_the_injected_sink() {
    let config = base_config();
    let sink = Arc::new(RecordingSink::default());
    let wiring = wiring_with(&config, Arc::clone(&sink), client_factory());
    wiring.hooks.success(&hook_event("async_get_cache", 2500));
    let events = wait_for(&sink, |events| !events.is_empty()).await;
    assert_eq!(events.len(), 1);
    let logged = &events[0];
    assert_eq!(logged.call_id, "call-1");
    assert_eq!(logged.payload.service, ServiceType::Redis);
    assert_eq!(logged.payload.call_type, "async_get_cache");
    assert_eq!(logged.payload.duration.to_bits(), 2.5_f64.to_bits());
    assert!(!logged.payload.is_error);
    assert_eq!(logged.payload.error, None);
    assert_eq!(logged.end_time, fixed_now());
    assert_eq!(
        logged.start_time,
        fixed_now()
            .checked_sub_signed(TimeDelta::milliseconds(2500))
            .unwrap()
    );
    wiring
        .hooks
        .failure(&hook_event("async_set_cache", 500), &Broken);
    let failed_events = wait_for(&sink, |received| received.len() >= 2).await;
    assert_eq!(failed_events.len(), 2);
    let failed = &failed_events[1];
    assert_eq!(failed.call_id, "call-2");
    assert!(failed.payload.is_error);
    assert_eq!(failed.payload.error.as_deref(), Some("the cache broke"));
    assert_eq!(failed.payload.call_type, "async_set_cache");
}

#[tokio::test]
async fn select_usage_redis_without_database_returns_none() {
    let config = select_config(Some(true));
    let wiring = wiring_for(&config);
    let env = BTreeMap::new();
    let resolve = live_secrets(env);
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: Some(75.5_f64),
    };
    let selected = RedisStartup {
        config: &config,
        secrets: &resolve,
        wiring: &wiring,
    }
    .select_usage_redis(None, &attach, None)
    .await
    .unwrap();
    assert!(selected.is_none());
    assert!(caches.all_calls().is_empty());
}

#[tokio::test]
async fn select_usage_redis_skips_absent_blocks() {
    let database = ConfigDatabase::open(vec![CONFIG_TABLE.to_owned()]).await;
    let config = select_config(Some(false));
    let wiring = wiring_for(&config);
    let env = BTreeMap::new();
    let resolve = live_secrets(env);
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: Some(75.5_f64),
    };
    let startup = RedisStartup {
        config: &config,
        secrets: &resolve,
        wiring: &wiring,
    };
    let selected = startup
        .select_usage_redis(Some(database.handle.client()), &attach, None)
        .await
        .unwrap();
    assert!(selected.is_none());
    assert!(caches.all_calls().is_empty());
    database.close().await;

    let null_database = config_database(r#"{"coordination_redis": null}"#).await;
    let null_selected = startup
        .select_usage_redis(Some(null_database.handle.client()), &attach, None)
        .await
        .unwrap();
    assert!(null_selected.is_none());
    assert!(caches.all_calls().is_empty());
    null_database.close().await;
}

#[tokio::test]
async fn select_usage_redis_ignores_a_saved_block_without_a_target() {
    let database = config_database(r#"{"coordination_redis": {"port": 6380}}"#).await;
    let config = shared_config();
    let wiring = wiring_for(&config);
    let refused = RefusedPort::bind().unwrap();
    let secrets = live_secrets(port_environment(refused.address.port()));
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: Some(75.5_f64),
    };
    let startup = RedisStartup {
        config: &config,
        secrets: &secrets,
        wiring: &wiring,
    };
    let current = startup.build_buffer_redis(None).await.unwrap().unwrap();
    let (logs, _guard) = capture_logs();
    let selected = startup
        .select_usage_redis(
            Some(database.handle.client()),
            &attach,
            Some(Arc::clone(&current)),
        )
        .await
        .unwrap()
        .expect("the existing client is kept");
    assert!(Arc::ptr_eq(&selected, &current));
    assert!(caches.all_calls().is_empty());
    assert!(logs.contents().contains(
        "coordination_redis saved in the database names no connection target; ignoring it."
    ));
    database.close().await;
}

#[tokio::test]
async fn select_usage_redis_warns_on_an_unreadable_saved_row() {
    let database = config_database("[]").await;
    let config = select_config(Some(false));
    let wiring = wiring_for(&config);
    let env = BTreeMap::new();
    let resolve = live_secrets(env);
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: Some(75.5_f64),
    };
    let (logs, _guard) = capture_logs();
    let startup = RedisStartup {
        config: &config,
        secrets: &resolve,
        wiring: &wiring,
    };
    let selected = startup
        .select_usage_redis(Some(database.handle.client()), &attach, None)
        .await
        .unwrap();
    assert!(selected.is_none());
    assert!(caches.all_calls().is_empty());
    let text = logs.contents();
    assert!(text.contains("Could not read coordination_redis from the database:"));
    assert!(text.contains("the general_settings row must be a JSON object"));
    database.close().await;
}

#[tokio::test]
async fn select_usage_redis_builds_and_attaches_the_saved_redis() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let database = config_database(&block_json(port)).await;
    let config = select_config(Some(true));
    let factory = client_factory();
    let sink = Arc::new(RecordingSink::default());
    let wiring = wiring_with(&config, Arc::clone(&sink), Arc::clone(&factory));
    let (caches, selected) = select_saved(&database, &config, &wiring).await;
    assert_eq!(selected.transport.family, RedisCacheFamily::Standalone);
    assert_eq!(
        selected.transport.settings.host.as_deref(),
        Some("127.0.0.1")
    );
    assert_eq!(selected.transport.settings.port, Some(i64::from(port)));
    assert_eq!(selected.default_ttl, DEFAULT_TTL);
    assert_eq!(selected.redis_major_version, MAJOR_VERSION);
    assert_core_attach(&caches, 75.5_f64);
    assert_eq!(
        caches.auth.calls(),
        vec![AttachCall::Attached {
            default_ttl: Some(75.5_f64)
        }]
    );
    assert_all_share(&caches, &selected);
    assert_wiring_shared(&selected, &wiring, &factory);
    database.close().await;
}

#[tokio::test]
async fn select_usage_redis_leaves_auth_in_memory_unless_enabled() {
    let refused = RefusedPort::bind().unwrap();
    let database = config_database(&block_json(refused.address.port())).await;
    let wiring = wiring_for(&select_config(None));
    let (disabled, first) = select_saved(&database, &select_config(Some(false)), &wiring).await;
    assert_core_attach(&disabled, 75.5_f64);
    assert!(disabled.auth.calls().is_empty());
    assert_all_share(&disabled, &first);
    let (absent, second) = select_saved(&database, &select_config(None), &wiring).await;
    assert_core_attach(&absent, 75.5_f64);
    assert!(absent.auth.calls().is_empty());
    assert_all_share(&absent, &second);
    database.close().await;
}

#[tokio::test]
async fn select_usage_redis_resolves_secrets_through_the_injected_lookup() {
    let refused = RefusedPort::bind().unwrap();
    let password_ref = "os.environ/oidc/env/REDIS_TOKEN";
    let row = secret_block_json(refused.address.port(), password_ref);
    let database = config_database(&row).await;
    let config = select_config(Some(false));
    let wiring = wiring_for(&config);
    let env = BTreeMap::from([
        ("REDIS_TOKEN".to_owned(), "real-token".to_owned()),
        ("oidc/env/REDIS_TOKEN".to_owned(), "decoy-token".to_owned()),
    ]);
    let resolve = live_secrets(env);
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: Some(75.5_f64),
    };
    let startup = RedisStartup {
        config: &config,
        secrets: &resolve,
        wiring: &wiring,
    };
    let selected = startup
        .select_usage_redis(Some(database.handle.client()), &attach, None)
        .await
        .unwrap()
        .expect("the saved redis builds");
    let password = selected
        .transport
        .settings
        .password
        .as_ref()
        .expect("the password resolved");
    assert_eq!(password.expose_secret(), "real-token");
    database.close().await;
}

#[tokio::test]
async fn select_usage_redis_reports_an_invalid_saved_secret() {
    let refused = RefusedPort::bind().unwrap();
    let row = secret_block_json(refused.address.port(), "os.environ/REDIS_FLAG");
    let database = config_database(&row).await;
    let config = select_config(Some(false));
    let wiring = wiring_for(&config);
    let env = BTreeMap::from([("REDIS_FLAG".to_owned(), "true".to_owned())]);
    let resolve = live_secrets(env);
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: Some(75.5_f64),
    };
    let startup = RedisStartup {
        config: &config,
        secrets: &resolve,
        wiring: &wiring,
    };
    let error = startup
        .select_usage_redis(Some(database.handle.client()), &attach, None)
        .await
        .err()
        .expect("a boolean secret stops startup");
    assert_eq!(error.to_string(), "the coordination Redis selection failed");
    assert!(caches.all_calls().is_empty());
    let DatabaseStepError::Redis(source) = error else {
        panic!("expected a Redis selection failure");
    };
    assert!(matches!(*source, CoordRedisError::Params(_)));
    database.close().await;
}

#[tokio::test]
async fn select_usage_redis_reports_invalid_document_settings() {
    let refused = RefusedPort::bind().unwrap();
    let database = config_database(&block_json(refused.address.port())).await;
    let config = invalid_settings_config();
    let wiring = wiring_for(&select_config(None));
    let env = BTreeMap::new();
    let resolve = live_secrets(env);
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: Some(75.5_f64),
    };
    let startup = RedisStartup {
        config: &config,
        secrets: &resolve,
        wiring: &wiring,
    };
    let error = startup
        .select_usage_redis(Some(database.handle.client()), &attach, None)
        .await
        .err()
        .expect("invalid settings stop startup");
    assert!(matches!(error, DatabaseStepError::Redis(_)));
    assert!(caches.all_calls().is_empty());
    database.close().await;
}

#[tokio::test]
async fn both_redis_steps_share_the_injected_wiring() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let env = port_environment(port);
    let database = config_database(&block_json(port)).await;
    let config = shared_config();
    let factory = client_factory();
    let wiring = wiring_with(
        &config,
        Arc::new(RecordingSink::default()),
        Arc::clone(&factory),
    );
    let (usage, buffer) = build_pair(&database, &config, &wiring, &env).await;
    assert_wiring_shared(&usage, &wiring, &factory);
    assert_wiring_shared(&buffer, &wiring, &factory);
    assert!(Arc::ptr_eq(&usage.transport.store, &buffer.transport.store));
    assert!(Arc::ptr_eq(&usage.hooks, &buffer.hooks));
    database.close().await;
}

#[tokio::test]
async fn events_from_both_redis_steps_reach_the_injected_sink() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let env = port_environment(port);
    let database = config_database(&block_json(port)).await;
    let config = shared_config();
    let sink = Arc::new(RecordingSink::default());
    let wiring = wiring_with(&config, Arc::clone(&sink), client_factory());
    let (usage, buffer) = build_pair(&database, &config, &wiring, &env).await;
    usage.hooks.success(&hook_event("usage_probe", 5));
    buffer
        .hooks
        .failure(&hook_event("buffer_probe", 7), &Broken);
    let events = wait_for(&sink, |events| {
        ["usage_probe", "buffer_probe"]
            .iter()
            .all(|kind| events.iter().any(|event| event.payload.call_type == *kind))
    })
    .await;
    let usage_event = events
        .iter()
        .find(|event| event.payload.call_type == "usage_probe")
        .expect("the usage event arrives");
    let buffer_event = events
        .iter()
        .find(|event| event.payload.call_type == "buffer_probe")
        .expect("the buffer event arrives");
    assert_eq!(usage_event.payload.service, ServiceType::Redis);
    assert!(!usage_event.payload.is_error);
    assert!(buffer_event.payload.is_error);
    assert_eq!(
        buffer_event.payload.error.as_deref(),
        Some("the cache broke")
    );
    assert!(!usage_event.call_id.is_empty());
    assert_ne!(usage_event.call_id, buffer_event.call_id);
    database.close().await;
}

#[tokio::test]
async fn build_buffer_redis_builds_from_environment() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let env = live_secrets(port_environment(port));
    let config = buffer_config(Some(ConfigValue::Bool(true)));
    let factory = client_factory();
    let wiring = wiring_with(
        &config,
        Arc::new(RecordingSink::default()),
        Arc::clone(&factory),
    );
    let cache = RedisStartup {
        config: &config,
        secrets: &env,
        wiring: &wiring,
    }
    .build_buffer_redis(None)
    .await
    .unwrap()
    .expect("the buffer redis builds");
    assert_eq!(cache.transport.family, RedisCacheFamily::Standalone);
    assert_eq!(cache.transport.settings.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(cache.transport.settings.port, Some(i64::from(port)));
    assert_eq!(cache.transport.settings.socket_timeout, Some(1.5_f64));
    assert_eq!(cache.default_ttl, DEFAULT_TTL);
    assert_eq!(cache.redis_major_version, MAJOR_VERSION);
    assert_wiring_shared(&cache, &wiring, &factory);
    let text_config = buffer_config(Some(ConfigValue::Text(String::from("true"))));
    let text_cache = RedisStartup {
        config: &text_config,
        secrets: &env,
        wiring: &wiring,
    }
    .build_buffer_redis(None)
    .await
    .unwrap()
    .expect("a text true enables the buffer");
    assert_eq!(text_cache.transport.settings.port, Some(i64::from(port)));
}

#[tokio::test]
async fn build_buffer_redis_skips_without_the_flag_or_target() {
    let refused = RefusedPort::bind().unwrap();
    let env = port_environment(refused.address.port());
    let wiring = wiring_for(&base_config());
    assert_buffer_skipped(None, &env, &wiring).await;
    assert_buffer_skipped(Some(ConfigValue::Bool(false)), &env, &wiring).await;
    let false_text = Some(ConfigValue::Text(String::from("false")));
    assert_buffer_skipped(false_text, &env, &wiring).await;
    let no_text = Some(ConfigValue::Text(String::from("no")));
    assert_buffer_skipped(no_text, &env, &wiring).await;
    let empty = BTreeMap::new();
    assert_buffer_skipped(Some(ConfigValue::Bool(true)), &empty, &wiring).await;
}

#[tokio::test]
async fn build_buffer_redis_reuses_the_usage_cache() {
    let refused = RefusedPort::bind().unwrap();
    let env = live_secrets(port_environment(refused.address.port()));
    let config = buffer_config(Some(ConfigValue::Bool(true)));
    let wiring = wiring_for(&config);
    let first = RedisStartup {
        config: &config,
        secrets: &env,
        wiring: &wiring,
    }
    .build_buffer_redis(None)
    .await
    .unwrap()
    .expect("the buffer redis builds");
    let reuse_config = buffer_config(None);
    let malformed = live_secrets(BTreeMap::from([(
        "REDIS_CLUSTER_NODES".to_owned(),
        String::from("not json"),
    )]));
    let selected = RedisStartup {
        config: &reuse_config,
        secrets: &malformed,
        wiring: &wiring,
    }
    .build_buffer_redis(Some(&first))
    .await
    .unwrap()
    .expect("the usage cache is reused");
    assert!(Arc::ptr_eq(&first, &selected));
}

#[tokio::test]
async fn build_buffer_redis_reports_malformed_cluster_nodes() {
    let config = buffer_config(Some(ConfigValue::Bool(true)));
    let wiring = wiring_for(&config);
    let env = live_secrets(BTreeMap::from([(
        "REDIS_CLUSTER_NODES".to_owned(),
        String::from("not json"),
    )]));
    let error = RedisStartup {
        config: &config,
        secrets: &env,
        wiring: &wiring,
    }
    .build_buffer_redis(None)
    .await
    .err()
    .expect("a malformed node list fails");
    assert_eq!(error.to_string(), "the coordination Redis selection failed");
    let DatabaseStepError::Redis(source) = error else {
        panic!("expected a Redis selection failure");
    };
    assert!(matches!(*source, CoordRedisError::ClusterNodes { .. }));
}

async fn open_beside_refused_writer(
    port: u16,
    reader: &ConfigDatabase,
    flags: &Arc<Availability>,
) -> (Config, BTreeMap<String, String>, OpenDatabase) {
    let url = format!("postgres://missing@127.0.0.1:{port}/postgres?sslmode=disable");
    let environment = environment_map(&[("DATABASE_URL", &url)]);
    let mut inputs = lifecycle_inputs();
    inputs.reader = Some(Arc::clone(&reader.handle.store));
    let config = load_config("", &[("DISABLE_SCHEMA_UPDATE", "true")]);
    let opened = open_database(&config, &environment, None, Arc::clone(flags), inputs)
        .await
        .unwrap()
        .unwrap();
    (config, environment, opened)
}

#[rstest]
#[case::reader_reachable(false)]
#[case::both_unavailable(true)]
#[tokio::test]
async fn persisted_redis_reads_the_replica_when_the_writer_refuses_connections(#[case] down: bool) {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let reader = config_database(&block_json(port)).await;
    let flags = Arc::new(Availability::default());
    let (config, environment, opened) = open_beside_refused_writer(port, &reader, &flags).await;
    let client = opened.client();
    assert!(same_store(client.reader, reader.handle.store.as_ref()));
    assert!(same_store(client.writer, opened.handle.store.as_ref()));
    let wiring = wiring_for(&config);
    let resolve = live_secrets(environment);
    let caches = RecordingCaches::default();
    let attach = UsageAttach {
        caches: caches.usage(),
        default_redis_ttl: None,
    };
    let startup = RedisStartup {
        config: &config,
        secrets: &resolve,
        wiring: &wiring,
    };
    let selected = startup
        .select_usage_redis(Some(client), &attach, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(selected.transport.settings.port, Some(i64::from(port)));
    flags.writer_unavailable.store(down, Ordering::SeqCst);
    flags.reader_unavailable.store(down, Ordering::SeqCst);
    let picked = startup
        .select_usage_redis(Some(client), &attach, None)
        .await;
    let port_seen = picked.unwrap().map(|redis| redis.transport.settings.port);
    assert_eq!(port_seen, (!down).then_some(Some(i64::from(port))));
    opened.lifecycle.stop().await;
    opened.running.shutdown().await;
    reader.close().await;
}
