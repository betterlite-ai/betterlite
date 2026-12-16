use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use betterlite_auth::auth_model_lists::credential::{CredentialEntry, CredentialSnapshot};
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::compatible_models::{MODEL_INFO_REFRESH_SECONDS, ModelList, ModelListCache};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server::proxy_router::handle::RouterHandle;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use super::super::ProductionStartup;
use super::super::router::SharedModelListCache;
use super::support::{detached_startup, environment_map, load_config};
use crate::lifespan::ports::StartupSteps as _;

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

fn installed_router(
    startup: &ProductionStartup,
    config: &Config,
    named_credential: bool,
) -> Arc<RouterHandle> {
    let mut parts = RouterParts::from_config(config, false);
    if named_credential {
        parts.entries[0].litellm_params.insert(
            "litellm_credential_name".to_owned(),
            Json::Text("cred-1".to_owned()),
        );
    }
    let router = ProxyRouter::build(parts).expect("the refresh router builds");
    let handle = Arc::new(RouterHandle::new(Some(router)));
    *startup
        .router
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Arc::clone(&handle);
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
        let offset = Duration::from_secs(u64::try_from(index).unwrap());
        let ttl = Duration::from_secs(60).saturating_add(offset);
        cache.set(&format!("k{index}"), model_list("m"), ttl);
    }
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
    *startup.creds.lock().unwrap_or_else(PoisonError::into_inner) =
        Arc::new(move || source.lock().unwrap().clone());
    let env = environment_map(&[]);
    let job = startup
        .router_refresh(&config, &env)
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
    let recording = Arc::clone(&cache);
    let injected: Arc<dyn ModelListCache> = recording;
    *startup
        .models
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = injected;
    let handle = installed_router(&startup, &config, false);
    let env = environment_map(&[]);
    let job = startup
        .router_refresh(&config, &env)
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
    let recording = Arc::clone(&cache);
    let injected: Arc<dyn ModelListCache> = recording;
    *startup
        .models
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = injected;
    let handle = installed_router(&startup, &config, false);
    let env = environment_map(&[]);
    let job = startup
        .router_refresh(&config, &env)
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
    *startup
        .models
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Arc::new(NoCache);
    let handle = installed_router(&startup, &config, false);
    let mut env = environment_map(&[]);
    let job = startup
        .router_refresh(&config, &env)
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

#[test]
fn shared_model_list_cache_treats_the_expiry_instant_as_expired() {
    let now = Instant::now();
    let later = now + Duration::from_secs(1);
    let cache = SharedModelListCache::default();
    cache.set_at("live", model_list("m"), Duration::from_secs(1), now);
    assert_eq!(cache.get_at("live", now), Some(model_list("m")));
    assert_eq!(cache.get_at("live", later), None);
    let exact = SharedModelListCache::default();
    exact.set_at("exact", model_list("old"), Duration::ZERO, now);
    assert_eq!(exact.get_at("exact", now), None);
    exact.set_at("exact", model_list("new"), Duration::from_secs(1), now);
    assert_eq!(exact.get_at("exact", now), Some(model_list("new")));
}

#[test]
fn shared_model_list_cache_serves_live_entries_repeatedly() {
    let cache = SharedModelListCache::default();
    let list = model_list("m0");
    cache.set("key", list.clone(), Duration::from_secs(60));
    assert_eq!(cache.get("key"), Some(list.clone()));
    assert_eq!(cache.get("key"), Some(list));
    assert_eq!(cache.get("missing"), None);
}

#[test]
fn shared_model_list_cache_expires_zero_ttl_entries() {
    let cache = SharedModelListCache::default();
    cache.set("expired", model_list("old"), Duration::ZERO);
    assert_eq!(cache.get("expired"), None);
}

#[test]
fn shared_model_list_cache_replaces_same_keys_and_purges_expired_entries() {
    let cache = SharedModelListCache::default();
    cache.set("key", model_list("old"), Duration::from_secs(60));
    cache.set("key", model_list("new"), Duration::from_secs(60));
    assert_eq!(cache.get("key"), Some(model_list("new")));
    cache.set("stale", model_list("stale"), Duration::ZERO);
    cache.set("fresh", model_list("fresh"), Duration::from_secs(60));
    assert_eq!(cache.get("stale"), None);
    assert_eq!(cache.get("fresh"), Some(model_list("fresh")));
}

#[test]
fn shared_model_list_cache_evicts_the_oldest_expiry_at_the_limit() {
    let cache = SharedModelListCache::default();
    fill_model_list_cache(&cache, 258);
    assert_eq!(cache.get("k0"), None);
    assert_eq!(cache.get("k1"), None);
    assert_eq!(cache.get("k2"), Some(model_list("m")));
    assert_eq!(cache.get("k257"), Some(model_list("m")));
}
