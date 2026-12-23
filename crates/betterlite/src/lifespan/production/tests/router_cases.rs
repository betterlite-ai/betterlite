use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_auth::auth_model_lists::credential::{CredentialEntry, CredentialSnapshot};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_context::dynamic_logging_cache::Clock;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::compatible_models::{MODEL_INFO_REFRESH_SECONDS, ModelList, ModelListCache};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server::proxy_router::handle::RouterHandle;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::yield_now;
use tokio::time::timeout;

use super::super::ProductionStartup;
use super::super::router::{SharedModelListCache, proxy_environment};
use super::lifespan_cases::{lifespan_inputs, run_shutdown};
use super::support::{detached_startup, empty_resources, environment_map, load_config};
use crate::lifespan::ports::StartupSteps as _;
use crate::lifespan::production::CredentialSource;
use crate::lifespan::startup as startup_lifespan;

const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);
const ONE_MODEL: &[u8] = br#"{"data":[{"id":"gpt-4o","context_length":4096}]}"#;

async fn read_request(stream: &mut TcpStream) -> String {
    let mut request = Vec::new();
    loop {
        let mut chunk = [0_u8; 4096];
        let count = stream.read(&mut chunk).await.unwrap();
        assert!(count > 0);
        request.extend_from_slice(&chunk[..count]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            return String::from_utf8(request).unwrap();
        }
    }
}

async fn answer(stream: &mut TcpStream, status: u16, body: &[u8], close: bool) -> String {
    let request = read_request(stream).await;
    let connection = if close { "connection: close\r\n" } else { "" };
    let head = format!(
        "HTTP/1.1 {status} X\r\n{connection}content-type: application/json\r\ncontent-length: {}\r\n\r\n",
        body.len()
    );
    if stream.write_all(head.as_bytes()).await.is_ok() {
        stream.write_all(body).await.unwrap_or_default();
    }
    request
}

#[derive(Clone, Copy)]
enum ServeMode {
    Separate,
    Reused,
}

async fn serve(
    listener: &TcpListener,
    count: usize,
    status: u16,
    body: &'static [u8],
    mode: ServeMode,
) -> Vec<String> {
    let mut requests = Vec::with_capacity(count);
    match mode {
        ServeMode::Separate => {
            for _ in 0..count {
                let (mut stream, _) = listener.accept().await.unwrap();
                requests.push(answer(&mut stream, status, body, true).await);
            }
        }
        ServeMode::Reused => {
            let (mut stream, _) = listener.accept().await.unwrap();
            for _ in 0..count {
                requests.push(answer(&mut stream, status, body, false).await);
            }
        }
    }
    requests
}

async fn run_against_server<F>(
    listener: &TcpListener,
    count: usize,
    status: u16,
    body: &'static [u8],
    work: F,
) -> (F::Output, Vec<String>)
where
    F: Future + Send,
    F::Output: Send,
{
    timeout(EXCHANGE_TIMEOUT, async {
        tokio::join!(
            work,
            serve(listener, count, status, body, ServeMode::Separate)
        )
    })
    .await
    .expect("the refresh and its server finish together")
}

fn refresh_config(api_base: &str) -> Config {
    let source = format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: {api_base}\n    model_info:\n      id: dep-1\n"
    );
    load_config(&source, &[])
}

fn install_model_cache(startup: &ProductionStartup, cache: Arc<dyn ModelListCache>) {
    let mut resources = empty_resources();
    resources.model_list_cache = Some(cache);
    startup.install_resources(resources);
}

fn installed_router(
    startup: &ProductionStartup,
    config: &Config,
    named_credential: bool,
) -> Arc<RouterHandle> {
    let mut parts = RouterParts::from_config(config, false, RouterConstruction::default());
    if named_credential {
        parts.entries[0].litellm_params.insert(
            "litellm_credential_name".to_owned(),
            Json::Text("cred-1".to_owned()),
        );
    }
    let router = ProxyRouter::build(parts).expect("the refresh router builds");
    let handle = Arc::new(RouterHandle::new(Some(router)));
    let mut resources = empty_resources();
    resources.router = Some(Arc::clone(&handle));
    startup.install_resources(resources);
    handle
}

fn credential_entry(key: &str) -> CredentialEntry {
    let mut values = JsonObject::new();
    values.insert("api_key".to_owned(), Json::Text(key.to_owned()));
    CredentialEntry {
        credential_name: "cred-1".to_owned(),
        credential_values: values,
    }
}

fn model_list(id: &str) -> ModelList {
    serde_json::from_str(&format!(r#"{{"data":[{{"id":"{id}"}}]}}"#)).unwrap()
}

fn fill_model_list_cache(cache: &SharedModelListCache, count: usize) {
    for index in 0..count {
        let seconds = 60_u64.saturating_add(u64::try_from(index).unwrap());
        cache.set(
            &format!("k{index}"),
            model_list("m"),
            Duration::from_secs(seconds),
        );
    }
}

struct TestClock {
    now: Mutex<f64>,
}

impl TestClock {
    fn at(now: f64) -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(now),
        })
    }

    fn set(&self, now: f64) {
        *self.now.lock().unwrap() = now;
    }
}

fn clocked_cache(clock: &Arc<TestClock>) -> SharedModelListCache {
    let shared = Arc::clone(clock);
    let reader: Clock = Arc::new(move || *shared.now.lock().unwrap());
    SharedModelListCache::with_clock(reader)
}

#[derive(Default)]
struct RecordingCache {
    inner: SharedModelListCache,
    ttls: Mutex<Vec<Duration>>,
}

impl RecordingCache {
    fn ttls(&self) -> Vec<Duration> {
        self.ttls.lock().unwrap().clone()
    }
}

impl ModelListCache for RecordingCache {
    fn get(&self, key: &str) -> Option<ModelList> {
        self.inner.get(key)
    }

    fn set(&self, key: &str, list: ModelList, ttl: Duration) {
        self.ttls.lock().unwrap().push(ttl);
        self.inner.set(key, list, ttl);
    }
}

struct NoCache;

impl ModelListCache for NoCache {
    fn get(&self, _key: &str) -> Option<ModelList> {
        None
    }

    fn set(&self, _key: &str, _list: ModelList, _ttl: Duration) {}
}

#[tokio::test]
async fn router_refresh_discovers_limits_into_the_live_router() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let config = refresh_config(&base);
    let startup = detached_startup();
    let handle = installed_router(&startup, &config, false);
    let env = environment_map(&[]);
    let job = startup
        .router_refresh(&config, &env)
        .await
        .unwrap()
        .expect("the refresh job exists");
    let ((), requests) = run_against_server(&listener, 1, 200, ONE_MODEL, job()).await;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("GET /v1/models HTTP/1.1"));
    let router = handle.get().expect("the router is installed");
    let discovered = router
        .discovery
        .get("dep-1")
        .expect("the discovered limits are stored");
    assert_eq!(discovered.limits.max_tokens, Some(4096));
    assert_eq!(discovered.limits.max_input_tokens, Some(4096));
    assert_eq!(discovered.limits.max_output_tokens, Some(4096));
}

#[tokio::test]
async fn runner_refreshes_discovered_limits_into_the_installed_router() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let config = refresh_config(&base);
    let startup = Arc::new(detached_startup());
    let handle = installed_router(&startup, &config, false);
    let env = environment_map(&[("LITELLM_MASTER_KEY", "sk-discovery-test")]);
    let mut inputs = lifespan_inputs(config, env, Arc::clone(&startup));
    let (launch, requests) = timeout(EXCHANGE_TIMEOUT, async {
        tokio::join!(
            startup_lifespan::start(&mut inputs),
            serve(&listener, 1, 200, ONE_MODEL, ServeMode::Separate)
        )
    })
    .await
    .expect("the runner and its discovery request finish together");
    let started = launch.expect("the lifespan starts").started;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("GET /v1/models HTTP/1.1"));
    let router = handle.get().expect("the router stays installed");
    timeout(EXCHANGE_TIMEOUT, async {
        while router.discovery.get("dep-1").is_none() {
            yield_now().await;
        }
    })
    .await
    .expect("the runner refresh discovers the deployment limits");
    let discovered = router
        .discovery
        .get("dep-1")
        .expect("the discovered limits are stored");
    assert_eq!(discovered.limits.max_tokens, Some(4096));
    assert_eq!(discovered.limits.max_input_tokens, Some(4096));
    assert_eq!(discovered.limits.max_output_tokens, Some(4096));
    run_shutdown(&inputs, started).await;
}

#[tokio::test]
async fn router_refresh_reads_named_credentials_from_the_current_snapshot() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let config = refresh_config(&base);
    let startup = detached_startup();
    let handle = installed_router(&startup, &config, true);
    let snapshot = Arc::new(Mutex::new(CredentialSnapshot::new(vec![credential_entry(
        "sk-first",
    )])));
    let source = Arc::clone(&snapshot);
    let credential_source: CredentialSource = Arc::new(move || source.lock().unwrap().clone());
    let mut resources = empty_resources();
    resources.credentials = Some(credential_source);
    startup.install_resources(resources);
    let env = environment_map(&[]);
    let job = startup
        .router_refresh(&config, &env)
        .await
        .unwrap()
        .expect("the refresh job exists");
    let ((), first) = run_against_server(&listener, 1, 200, ONE_MODEL, job()).await;
    assert!(
        first[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-first")
    );
    assert!(handle.get().unwrap().discovery.get("dep-1").is_some());
    *snapshot.lock().unwrap() = CredentialSnapshot::new(vec![credential_entry("sk-second")]);
    handle.get().unwrap().discovery.delete("dep-1");
    let ((), second) = run_against_server(&listener, 1, 200, ONE_MODEL, job()).await;
    assert!(
        second[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-second")
    );
    assert!(handle.get().unwrap().discovery.get("dep-1").is_some());
}

#[tokio::test]
async fn router_refresh_caches_successful_lists_with_the_refresh_ttl() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let config = refresh_config(&base);
    let startup = detached_startup();
    let cache = Arc::new(RecordingCache::default());
    install_model_cache(&startup, Arc::<RecordingCache>::clone(&cache));
    let handle = installed_router(&startup, &config, false);
    let env = environment_map(&[]);
    let job = startup
        .router_refresh(&config, &env)
        .await
        .unwrap()
        .expect("the refresh job exists");
    let work = async {
        job().await;
        handle.get().unwrap().discovery.delete("dep-1");
        job().await;
    };
    let ((), requests) = run_against_server(&listener, 1, 200, ONE_MODEL, work).await;
    assert_eq!(requests.len(), 1);
    assert_eq!(
        cache.ttls(),
        vec![Duration::from_secs(MODEL_INFO_REFRESH_SECONDS)]
    );
    let discovered = handle
        .get()
        .unwrap()
        .discovery
        .get("dep-1")
        .expect("the second refresh repopulates discovery from the cache");
    assert_eq!(discovered.limits.max_tokens, Some(4096));
}

#[tokio::test]
async fn router_refresh_caches_failed_lists_with_the_failure_ttl() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let config = refresh_config(&base);
    let startup = detached_startup();
    let cache = Arc::new(RecordingCache::default());
    install_model_cache(&startup, Arc::<RecordingCache>::clone(&cache));
    let handle = installed_router(&startup, &config, false);
    let env = environment_map(&[]);
    let job = startup
        .router_refresh(&config, &env)
        .await
        .unwrap()
        .expect("the refresh job exists");
    let work = async {
        job().await;
        job().await;
    };
    let ((), requests) = run_against_server(&listener, 1, 500, b"", work).await;
    assert_eq!(requests.len(), 1);
    assert_eq!(cache.ttls(), vec![Duration::from_secs(60)]);
    assert!(handle.get().unwrap().discovery.get("dep-1").is_none());
}

#[tokio::test]
async fn router_refresh_rejects_an_invalid_proxy_environment_at_setup() {
    let startup = detached_startup();
    let env = environment_map(&[("DISABLE_AIOHTTP_TRUST_ENV", "maybe")]);
    let error = startup
        .router_refresh(&load_config("", &[]), &env)
        .await
        .err()
        .expect("an invalid proxy flag is rejected");
    assert_eq!(error.step, "router_refresh");
    assert!(error.to_string().contains("DISABLE_AIOHTTP_TRUST_ENV"));
}

#[tokio::test]
async fn router_refresh_reuses_the_configured_http_client() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let config = refresh_config(&base);
    let startup = detached_startup();
    let injected: Arc<dyn ModelListCache> = Arc::new(NoCache);
    install_model_cache(&startup, injected);
    let handle = installed_router(&startup, &config, false);
    let mut env = environment_map(&[]);
    let job = startup
        .router_refresh(&config, &env)
        .await
        .unwrap()
        .expect("the refresh job exists");
    env.insert("DISABLE_AIOHTTP_TRUST_ENV".to_owned(), "maybe".to_owned());
    let work = async {
        job().await;
        handle.get().unwrap().discovery.delete("dep-1");
        job().await;
    };
    let ((), requests) = timeout(EXCHANGE_TIMEOUT, async {
        tokio::join!(work, serve(&listener, 2, 200, ONE_MODEL, ServeMode::Reused))
    })
    .await
    .expect("the reused client sends both requests on one connection");
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request.starts_with("GET /v1/models HTTP/1.1"))
    );
}

#[tokio::test]
async fn router_refresh_uses_the_injected_http_client_without_resolving_the_environment() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let config = refresh_config(&base);
    let startup = detached_startup();
    let handle = installed_router(&startup, &config, false);
    let policy = Arc::new(ProxyPolicy {
        no_proxy: String::new(),
        primary: BTreeMap::new(),
        fallback: BTreeMap::new(),
        warnings: Vec::new(),
    });
    let mut client = ProxiedClient::outbound(&policy).expect("the injected client builds");
    client.limits.header_bytes = 1;
    let mut resources = empty_resources();
    resources.http_client = Some(Arc::new(client));
    startup.install_resources(resources);
    let env = environment_map(&[("DISABLE_AIOHTTP_TRUST_ENV", "maybe")]);
    let job = startup
        .router_refresh(&config, &env)
        .await
        .expect("an injected client skips environment resolution")
        .expect("the refresh job exists");
    let ((), requests) = run_against_server(&listener, 1, 200, ONE_MODEL, job()).await;
    assert_eq!(requests.len(), 1);
    assert!(
        handle
            .get()
            .expect("the router is installed")
            .discovery
            .get("dep-1")
            .is_none()
    );
}

#[test]
fn shared_model_list_cache_keeps_entries_at_the_exact_expiry_instant() {
    let clock = TestClock::at(100.0_f64);
    let cache = clocked_cache(&clock);
    cache.set("live", model_list("m"), Duration::from_secs(1));
    clock.set(101.0_f64);
    assert_eq!(cache.get("live"), Some(model_list("m")));
    clock.set(102.0_f64);
    assert_eq!(cache.get("live"), None);
    let zero_clock = TestClock::at(200.0_f64);
    let zero_cache = clocked_cache(&zero_clock);
    zero_cache.set("zero", model_list("z"), Duration::ZERO);
    assert_eq!(zero_cache.get("zero"), Some(model_list("z")));
    zero_clock.set(201.0_f64);
    assert_eq!(zero_cache.get("zero"), None);
}

#[test]
fn shared_model_list_cache_serves_live_entries_repeatedly() {
    let clock = TestClock::at(100.0_f64);
    let cache = clocked_cache(&clock);
    let list = model_list("m0");
    cache.set("key", list.clone(), Duration::from_secs(60));
    assert_eq!(cache.get("key"), Some(list.clone()));
    assert_eq!(cache.get("key"), Some(list));
    assert_eq!(cache.get("missing"), None);
}

#[test]
fn shared_model_list_cache_preserves_a_live_expiry_when_replacing_the_value() {
    let clock = TestClock::at(100.0_f64);
    let cache = clocked_cache(&clock);
    cache.set("key", model_list("failure"), Duration::from_secs(10));
    clock.set(105.0_f64);
    cache.set("key", model_list("success"), Duration::from_secs(300));
    clock.set(110.0_f64);
    assert_eq!(cache.get("key"), Some(model_list("success")));
    clock.set(115.0_f64);
    assert_eq!(cache.get("key"), None);
    cache.set("key", model_list("fresh"), Duration::from_secs(300));
    clock.set(200.0_f64);
    assert_eq!(cache.get("key"), Some(model_list("fresh")));
}

#[test]
fn shared_model_list_cache_replaces_same_keys_and_purges_expired_entries() {
    let clock = TestClock::at(100.0_f64);
    let cache = clocked_cache(&clock);
    cache.set("key", model_list("old"), Duration::from_secs(60));
    cache.set("key", model_list("new"), Duration::from_secs(60));
    assert_eq!(cache.get("key"), Some(model_list("new")));
    cache.set("stale", model_list("stale"), Duration::ZERO);
    cache.set("fresh", model_list("fresh"), Duration::from_secs(60));
    assert_eq!(cache.get("stale"), None);
    assert_eq!(cache.get("fresh"), Some(model_list("fresh")));
}

#[test]
fn shared_model_list_cache_evicts_the_oldest_expiry_at_the_default_limit() {
    let clock = TestClock::at(1000.0_f64);
    let cache = clocked_cache(&clock);
    fill_model_list_cache(&cache, 201);
    assert_eq!(cache.get("k0"), None);
    assert_eq!(cache.get("k1"), Some(model_list("m")));
    assert_eq!(cache.get("k200"), Some(model_list("m")));
}

#[test]
fn discovery_only_copies_proxy_inputs() {
    let expected = environment_map(&[
        ("AIOHTTP_TRUST_ENV", "1"),
        ("DISABLE_AIOHTTP_TRUST_ENV", "0"),
        ("REQUEST_METHOD", "GET"),
        ("NETRC", "test.netrc"),
        ("HOME", "/home/test"),
        ("HTTP_PROXY", "http://one"),
        ("https_proxy", "http://two"),
        ("No_Proxy", "example.org"),
        ("all_proxy", ""),
    ]);
    let mut env = expected.clone();
    env.extend(environment_map(&[
        ("LITELLM_MASTER_KEY", "sk-test"),
        ("OPENAI_API_KEY", "sk-provider"),
        ("DATABASE_URL", "postgres://private"),
        ("UNRELATED_PROXY", "private"),
    ]));
    assert_eq!(proxy_environment(&env), expected);
}
