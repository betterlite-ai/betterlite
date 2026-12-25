use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::post;
use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
use betterlite_models::lemonade_model_metadata::LemonadeCredentials;
use betterlite_models::ollama_model_metadata::{LiteLlmGlobals, OllamaSettings};
use betterlite_models::source::CatalogStore;
use betterlite_router_ports::proxy_router::model_info::{LiveSources, SelfHostedLookups};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinSet;

use betterlite_cache::disk::Clock;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::scalars::{FloatOrText, IntOrText};
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_router::redis_failure_policy::Settings as PolicySettings;
use betterlite_router::routing_state_store::BreakerClock;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::shared_ports::cache::{CacheAttachTargets, ConfigCacheSlot};
use betterlite_server_ops::coord_redis_boot::attach::{ConfigCacheTarget, UsageCacheTarget};
use betterlite_server_ops::redis_cache_wiring::build::{RedisCacheRequest, RedisCacheWiring};
use betterlite_test_ports::refused_port::RefusedPort;
use jiff::tz::TimeZoneDatabase;
use tokio::sync::Mutex as AsyncMutex;

use super::super::plugins::BootPlugins;
use super::super::{
    CacheBoot, CacheBootInputs, RouterBootError, RouterBootInputs, boot_cache, boot_router,
};

const OLLAMA_REPLY: &str = r#"{"model_info":{"llama.context_length":8192},"template":"{{ if .Tools }}Use the supplied functions.{{ end }}"}"#;

async fn ollama_show(State(calls): State<Arc<AtomicU64>>) -> impl IntoResponse {
    calls.fetch_add(1, Ordering::SeqCst);
    ([(header::CONTENT_TYPE, "application/json")], OLLAMA_REPLY)
}

pub(crate) async fn ollama_server() -> (String, Arc<AtomicU64>, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicU64::new(0));
    let app = Router::new()
        .route("/api/show", post(ollama_show))
        .with_state(Arc::clone(&calls));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), calls, tasks)
}

#[derive(Clone)]
struct HeldShow {
    calls: Arc<AtomicU64>,
    received: Arc<Notify>,
    release: Arc<Notify>,
}

async fn held_ollama_show(State(state): State<HeldShow>) -> impl IntoResponse {
    if state.calls.fetch_add(1, Ordering::SeqCst) > 0 {
        return ([(header::CONTENT_TYPE, "application/json")], OLLAMA_REPLY);
    }
    state.received.notify_one();
    state.release.notified().await;
    (
        [(header::CONTENT_TYPE, "application/json")],
        r#"{"model_info":{"llama.context_length":2048},"template":"{{ if .Tools }}Use the supplied functions.{{ end }}"}"#,
    )
}

pub(crate) async fn held_ollama_server() -> (
    String,
    Arc<AtomicU64>,
    Arc<Notify>,
    Arc<Notify>,
    JoinSet<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicU64::new(0));
    let received = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let state = HeldShow {
        calls: Arc::clone(&calls),
        received: Arc::clone(&received),
        release: Arc::clone(&release),
    };
    let app = Router::new()
        .route("/api/show", post(held_ollama_show))
        .with_state(state);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), calls, received, release, tasks)
}

pub(crate) fn ollama_lookups(base: String) -> SelfHostedLookups {
    SelfHostedLookups {
        client: test_client(),
        credentials: SelfHostedCredentials {
            ollama: OllamaSettings {
                api_key: None,
                api_base: Some(base),
            },
            globals: LiteLlmGlobals {
                api_key: None,
                openai_key: None,
                secret_manager_api_key: None,
            },
            lemonade: LemonadeCredentials {
                api_base: None,
                api_key: None,
                lemonade_key: None,
            },
        },
    }
}

pub(crate) fn config_with_lookup(source: &str, pairs: &[(&str, &str)]) -> Config {
    let lookup = environment(pairs);
    ConfigLoader { lookup }
        .load(source)
        .expect("the config loads")
}

pub(crate) fn config_from(source: &str) -> Config {
    config_with_lookup(source, &[])
}

pub(crate) fn inject(config: &mut Config, key: &str, value: ConfigValue) {
    config.document.values.insert(key.to_owned(), value);
}

pub(crate) fn text(value: &str) -> ConfigValue {
    ConfigValue::Text(value.to_owned())
}

pub(crate) fn number(value: i64) -> ConfigValue {
    ConfigValue::Number(serde_json::Number::from(value))
}

pub(crate) fn boolean(value: bool) -> ConfigValue {
    ConfigValue::Bool(value)
}

pub(crate) fn list(items: Vec<ConfigValue>) -> ConfigValue {
    ConfigValue::List(items)
}

pub(crate) fn config_object(entries: Vec<(&str, ConfigValue)>) -> ConfigObject {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

pub(crate) fn object(entries: Vec<(&str, ConfigValue)>) -> ConfigValue {
    ConfigValue::Object(config_object(entries))
}

pub(crate) fn enable_cache(config: &mut Config, params: ConfigValue) {
    let settings = object(vec![("cache", boolean(true)), ("cache_params", params)]);
    inject(config, "litellm_settings", settings);
}

pub(crate) fn enable_cache_with_auth(config: &mut Config, params: ConfigValue) {
    let settings = object(vec![
        ("cache", boolean(true)),
        ("enable_redis_auth_cache", boolean(true)),
        ("cache_params", params),
    ]);
    inject(config, "litellm_settings", settings);
}

pub(crate) fn model(name: &str, params: ConfigValue) -> ConfigValue {
    object(vec![("model_name", text(name)), ("litellm_params", params)])
}

pub(crate) fn model_with_info(name: &str, params: ConfigValue, info: ConfigValue) -> ConfigValue {
    object(vec![
        ("model_name", text(name)),
        ("litellm_params", params),
        ("model_info", info),
    ])
}

pub(crate) fn inject_models(config: &mut Config, models: Vec<ConfigValue>) {
    inject(config, "model_list", list(models));
}

pub(crate) fn raw_model_id(config: &Config) -> Option<String> {
    let info = raw_model_info(config)?;
    match info.get("id") {
        Some(ConfigValue::Text(id)) => Some(id.clone()),
        Some(
            ConfigValue::Null
            | ConfigValue::Bool(_)
            | ConfigValue::Number(_)
            | ConfigValue::List(_)
            | ConfigValue::Object(_),
        )
        | None => None,
    }
}

pub(crate) fn raw_model_info(config: &Config) -> Option<&ConfigObject> {
    let ConfigValue::List(entries) = config.document.values.get("model_list")? else {
        return None;
    };
    let ConfigValue::Object(entry) = entries.first()? else {
        return None;
    };
    let ConfigValue::Object(info) = entry.get("model_info")? else {
        return None;
    };
    Some(info)
}

pub(crate) fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AttachCall {
    Attached { default_ttl: Option<f64> },
    Replaced,
}

struct Recorded {
    call: AttachCall,
    redis: Arc<RedisCache>,
}

#[derive(Default)]
pub(crate) struct RecordingTarget {
    calls: Mutex<Vec<Recorded>>,
}

impl RecordingTarget {
    pub(crate) fn calls(&self) -> Vec<AttachCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|recorded| recorded.call.clone())
            .collect()
    }

    pub(crate) fn caches(&self) -> Vec<Arc<RedisCache>> {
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

pub(crate) struct RecordingConfigSlot {
    pub(crate) target: RecordingTarget,
    pub(crate) has_redis: bool,
}

impl ConfigCacheTarget for RecordingConfigSlot {
    fn replace_redis(&self, redis: Arc<RedisCache>) {
        self.target.record(AttachCall::Replaced, redis);
    }
}

impl ConfigCacheSlot for RecordingConfigSlot {
    fn has_redis(&self) -> bool {
        self.has_redis
    }

    fn as_target(&self) -> &dyn ConfigCacheTarget {
        self
    }
}

pub(crate) struct RecordingCaches {
    pub(crate) spend: Arc<RecordingTarget>,
    pub(crate) cli: Arc<RecordingTarget>,
    pub(crate) config: Arc<RecordingConfigSlot>,
    pub(crate) auth: Arc<RecordingTarget>,
}

impl RecordingCaches {
    pub(crate) fn new(has_redis: bool) -> Arc<Self> {
        Arc::new(Self {
            spend: Arc::new(RecordingTarget::default()),
            cli: Arc::new(RecordingTarget::default()),
            config: Arc::new(RecordingConfigSlot {
                target: RecordingTarget::default(),
                has_redis,
            }),
            auth: Arc::new(RecordingTarget::default()),
        })
    }

    pub(crate) fn targets(&self) -> CacheAttachTargets {
        CacheAttachTargets {
            spend_counter: Arc::<RecordingTarget>::clone(&self.spend),
            cli_sso: Arc::<RecordingTarget>::clone(&self.cli),
            config: Arc::<RecordingConfigSlot>::clone(&self.config),
            auth: Arc::<RecordingTarget>::clone(&self.auth),
        }
    }
}

struct NoopHooks;

impl ServiceHooks for NoopHooks {
    fn success(&self, _event: &ServiceEvent) {}

    fn failure(&self, _event: &ServiceEvent, _error: &(dyn StdError + Send + Sync)) {}
}

fn policy() -> PolicySettings {
    PolicySettings {
        enabled: true,
        failure_threshold: 3,
        recovery_timeout: Duration::from_secs(10),
        timeout_min_duration: Duration::from_secs(60),
        timeout_log_interval: Duration::from_secs(60),
    }
}

fn zero_clock() -> BreakerClock {
    Arc::new(|| Duration::ZERO)
}

pub(crate) fn wiring() -> RedisCacheWiring {
    RedisCacheWiring {
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(NoopHooks),
        policy: policy(),
        clock: zero_clock(),
        default_ttl: 120,
        default_major_version: 7,
    }
}

pub(crate) fn cache_clock() -> Clock {
    Arc::new(|| 0.0_f64)
}

fn overrides(port: u16) -> RedisOverrides {
    RedisOverrides {
        host: Some("127.0.0.1".to_owned()),
        port: Some(IntOrText::Value(i64::from(port))),
        db: None,
        username: None,
        password: None,
        url: None,
        ssl: None,
        socket_timeout: Some(FloatOrText::Value(1.0_f64)),
        socket_connect_timeout: Some(FloatOrText::Value(1.0_f64)),
        socket_keepalive: None,
        max_connections: None,
        health_check_interval: None,
        credential_provider: false,
        startup_nodes: None,
        sentinel_nodes: None,
        sentinel_password: None,
        service_name: None,
        ssl_password: None,
        gcp_service_account: None,
        gcp_ssl_ca_certs: None,
        azure_redis_ad_token: None,
        azure_client_id: None,
        azure_tenant_id: None,
        azure_client_secret: None,
        aws_iam_auth: None,
        aws_iam_user_name: None,
        aws_iam_cache_name: None,
        aws_iam_region: None,
        aws_iam_serverless: None,
        passthrough: BTreeMap::new(),
    }
}

pub(crate) fn refused_port() -> RefusedPort {
    RefusedPort::bind().expect("a refused port")
}

pub(crate) fn test_client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
        .expect("the proxy policy resolves");
    ProxiedClient::outbound(&Arc::new(policy)).expect("the outbound client builds")
}

pub(crate) fn redis_params(port: u16, password: Option<&str>) -> ConfigValue {
    let mut entries = vec![
        ("type", text("redis")),
        ("host", text("127.0.0.1")),
        ("port", number(i64::from(port))),
    ];
    if let Some(secret) = password {
        entries.push(("password", text(secret)));
    }
    object(entries)
}

pub(crate) fn existing_router() -> ProxyRouter {
    let config = config_from("{}");
    let parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    ProxyRouter::build(parts).expect("the empty router builds")
}

pub(crate) async fn standalone_cache() -> (Arc<RedisCache>, RefusedPort) {
    let refused = refused_port();
    let request = RedisCacheRequest {
        overrides: overrides(refused.address.port()),
        family: RedisCacheFamily::Standalone,
        namespace: None,
        redis_flush_size: None,
    };
    let cache = wiring()
        .build(request, &environment(&[]))
        .await
        .expect("the cache builds against a refused port");
    (Arc::new(cache), refused)
}

pub(crate) struct BootEnv {
    pub(crate) references: BTreeMap<String, String>,
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) secrets: SecretLookup,
    pub(crate) live_secrets: LiveSecrets,
    pub(crate) caches: Arc<RecordingCaches>,
    pub(crate) router: Arc<RouterHandle>,
    pub(crate) wiring: Arc<RedisCacheWiring>,
    pub(crate) usage: Option<Arc<RedisCache>>,
    pub(crate) clock: Clock,
    pub(crate) timezones: TimeZoneDatabase,
    pub(crate) client: ProxiedClient,
}

impl BootEnv {
    pub(crate) fn new(environment: BTreeMap<String, String>) -> Self {
        let live_secrets = LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(AsyncMutex::new(environment.clone())),
        };
        Self {
            references: environment.clone(),
            environment,
            secrets: SecretLookup::environment_only(),
            live_secrets,
            caches: RecordingCaches::new(false),
            router: Arc::new(RouterHandle::new(None)),
            wiring: Arc::new(wiring()),
            usage: None,
            clock: cache_clock(),
            timezones: TimeZoneDatabase::from_env(),
            client: test_client(),
        }
    }

    pub(crate) fn with_secrets(mut self, secrets: SecretLookup) -> Self {
        self.secrets = secrets;
        self
    }

    pub(crate) fn with_references(mut self, references: BTreeMap<String, String>) -> Self {
        self.references = references;
        self
    }

    pub(crate) fn with_usage(mut self, usage: Arc<RedisCache>) -> Self {
        self.usage = Some(usage);
        self
    }

    pub(crate) fn with_timezones(mut self, timezones: TimeZoneDatabase) -> Self {
        self.timezones = timezones;
        self
    }

    fn cache_inputs<'boot>(&'boot self, config: &'boot Config) -> CacheBootInputs<'boot> {
        CacheBootInputs {
            config,
            secrets: &self.secrets,
            references: &self.references,
            environment: &self.environment,
            live_secrets: &self.live_secrets,
            usage_redis: self.usage.as_ref().map(Arc::clone),
            attach: self.caches.targets(),
            wiring: Arc::clone(&self.wiring),
            router: Arc::clone(&self.router),
            clock: Arc::clone(&self.clock),
        }
    }

    pub(crate) fn boot(&self, config: &Config) -> Result<CacheBoot, RouterBootError> {
        boot_cache(self.cache_inputs(config))
    }

    pub(crate) fn run(
        &self,
        config: &mut Config,
        cache: &CacheBoot,
        plugins: BootPlugins,
    ) -> Result<(), RouterBootError> {
        let live = LiveSources {
            model_cost: Arc::new(CatalogStore::bundled()),
            lookups: SelfHostedLookups {
                client: self.client.clone(),
                credentials: SelfHostedCredentials::from_config(config),
            },
        };
        boot_router(RouterBootInputs {
            config,
            secrets: &self.secrets,
            references: &self.references,
            environment: &self.environment,
            timezones: &self.timezones,
            live,
            cache,
            handle: self.router.as_ref(),
            plugins,
        })
    }

    pub(crate) fn router(&self) -> Option<Arc<ProxyRouter>> {
        self.router.get()
    }
}

pub(crate) fn run_without_cache(env: &BootEnv, config: &mut Config) -> Result<(), RouterBootError> {
    let disabled = config_from("{}");
    let cache = env.boot(&disabled)?;
    env.run(config, &cache, BootPlugins::default())
}
