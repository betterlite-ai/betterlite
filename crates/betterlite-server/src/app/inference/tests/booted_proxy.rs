use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Extension, Request as Incoming, State};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use axum::routing::post;
use axum::serve as serve_http;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_key_lookup::{KeyAuthenticator, KeyLookupOutcome};
use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_rate_limit::limiter_records::CacheCounterValue;
use betterlite_rate_limit::rate_limit_window_store::CounterCache as _;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::MinuteCounter;
use betterlite_server_management::python_hooks::PythonHooks;
use num_traits::ToPrimitive as _;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::sleep;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::app::start;
use crate::proxy_logging::adapters::limiter::legacy::{LegacyLimiterInputs, legacy_limiter};
use crate::proxy_logging::v3_limiter::caches::UsageCachePorts;
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared_from_process;
use crate::state::shared::Shared;
use crate::state::{ServerState, logging_wiring};

const KEY: &str = "sk-priority-parity";
pub(crate) const HELLO: &str =
    r#"{"model":"limited-chat","messages":[{"role":"user","content":"Say hello."}]}"#;
pub(crate) const CHAT: &str = "/v1/chat/completions";
pub(crate) const ANSWER: &str = r#"{"id":"chatcmpl-priority-parity","object":"chat.completion","created":1700000000,"model":"gpt-4o-mini-2024-07-18","choices":[{"index":0,"message":{"role":"assistant","content":"Hello."},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;
// the oracle cases' deployment, with retries off so every refusal is the hook's
pub(crate) const CONFIG: &str = "general_settings:\n  master_key: sk-priority-master\nmodel_list:\n  - model_name: limited-chat\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: '{upstream}'\n      api_key: oracle-key\nrouter_settings:\n  num_retries: 0\n";
// the success log runs on the server's tracker, which also holds long-lived waiters, so the wait polls the cache for at most 10 s
pub(crate) const POLL: Duration = Duration::from_millis(20);
pub(crate) const POLLS: u16 = 500;

// the provider router the test chose, and how many calls reached it
struct Upstream {
    address: SocketAddr,
    calls: Arc<AtomicUsize>,
    _server: JoinSet<()>,
}

// a booted gateway as the binary serves it: application(), then the startup that installs the hooks
pub(crate) struct Proxy {
    pub(crate) router: Router,
    pub(crate) state: Arc<ServerState>,
    upstream: Upstream,
}

pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) text: String,
}

// stands in for the row /key/generate writes: every presented key resolves to the one key the test configured
struct GeneratedKey {
    auth: UserAPIKeyAuth,
}

#[async_trait]
impl KeyAuthenticator for GeneratedKey {
    async fn authenticate(&self, _presented: &str) -> Result<KeyLookupOutcome, KeyLookupError> {
        Ok(KeyLookupOutcome {
            auth: self.auth.clone(),
            hashed_token: hashed(&self.auth),
        })
    }
}

// the key's own fields, with the presented key as its api_key
#[must_use]
pub(crate) fn key(fields: &str) -> UserAPIKeyAuth {
    let mut wire: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    let _absent = wire.insert("api_key".to_owned(), JsonData::String(KEY.to_owned()));
    UserAPIKeyAuth::construct(AuthInput::Dict(wire)).unwrap()
}

#[must_use]
pub(crate) fn hashed(auth: &UserAPIKeyAuth) -> String {
    account_limits(auth).hashed_api_key.unwrap().to_owned()
}

// a provider that gives every chat call the same completion
#[must_use]
pub(crate) fn answering(answer: &'static str) -> Router {
    Router::new().route(
        CHAT,
        post(move || async move { ([(header::CONTENT_TYPE, "application/json")], answer) }),
    )
}

async fn counted(State(calls): State<Arc<AtomicUsize>>, request: Incoming, next: Next) -> Response {
    let _before = calls.fetch_add(1, Ordering::SeqCst);
    next.run(request).await
}

async fn serve_provider(provider: Router) -> Upstream {
    let calls = Arc::new(AtomicUsize::new(0));
    let counting = provider.layer(from_fn_with_state(Arc::clone(&calls), counted));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut server = JoinSet::new();
    server.spawn(async move {
        serve_http(listener, counting).await.unwrap();
    });
    Upstream {
        address,
        calls,
        _server: server,
    }
}

// the binary's lifespan puts the legacy handler in the limiter slot before the application registers its loggers
fn install_legacy(shared: &Shared, tasks: &TaskTracker) {
    let limiter = legacy_limiter(LegacyLimiterInputs {
        usage_cache: shared.proxy_logging.internal_usage_cache(),
        router: Arc::clone(&shared.router),
        tasks: Arc::new(tasks.clone()),
        set_verbose: false,
    });
    shared
        .proxy_logging
        .install_legacy_limiter(limiter)
        .unwrap();
}

// the config names the provider as {upstream}; the key answers every bearer the test sends
pub(crate) async fn boot(
    config: &str,
    environment: &[(&str, &str)],
    auth: UserAPIKeyAuth,
    provider: Router,
) -> Proxy {
    let upstream = serve_provider(provider).await;
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    let source = config.replace("{upstream}", &format!("http://{}/v1", upstream.address));
    let loaded = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(&source)
    .unwrap();
    let chat = chat_executor(&loaded, &lookup, StdRng::seed_from_u64(9)).unwrap();
    let shared = shared_from_process(&loaded, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    let tasks = TaskTracker::new();
    if loaded.sections.proxy_hook_selection.legacy_rate_limiting {
        install_legacy(&shared, &tasks);
    }
    let (router, state) = application(&loaded, chat, shared, &tasks).await.unwrap();
    start(&state).await.unwrap();
    let authenticator: Arc<dyn KeyAuthenticator> = Arc::new(GeneratedKey { auth });
    Proxy {
        router: router.layer(Extension(authenticator)),
        state,
        upstream,
    }
}

// the response before its body is read, so a test can hold or drop a stream
pub(crate) async fn open(router: Router, path: &str, body: &str) -> Response {
    let request = Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    router.oneshot(request).await.unwrap()
}

pub(crate) async fn read(response: Response) -> Answer {
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Answer {
        status,
        headers,
        text: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

pub(crate) async fn chat(proxy: &Proxy, body: &str) -> Answer {
    read(open(proxy.router.clone(), CHAT, body).await).await
}

#[must_use]
pub(crate) fn header_text<'answer>(answer: &'answer Answer, name: &str) -> Option<&'answer str> {
    answer
        .headers
        .get(name)
        .map(|value| value.to_str().unwrap())
}

#[must_use]
pub(crate) fn provider_calls(proxy: &Proxy) -> usize {
    proxy.upstream.calls.load(Ordering::SeqCst)
}

// a counter through the limiter's own cache port; increments may come back as floats
pub(crate) async fn count(proxy: &Proxy, key: &str) -> Option<i64> {
    let counters = UsageCachePorts {
        cache: proxy.state.shared.proxy_logging.internal_usage_cache(),
    };
    match counters.get_cache(key, true).await? {
        CacheCounterValue::Int(whole) => Some(whole),
        CacheCounterValue::Float(counted) => counted.to_i64(),
        CacheCounterValue::Text(_) | CacheCounterValue::Bytes(_) => None,
    }
}

// the legacy handler's counter object under a minute key, as the internal usage cache holds it
async fn minute_counter(proxy: &Proxy, key: &str) -> Option<MinuteCounter> {
    let cache = proxy.state.shared.proxy_logging.internal_usage_cache();
    let stored = cache.async_get_cache(key, true).await?;
    Some(serde_json::from_str(&serde_json::to_string(&stored).unwrap()).unwrap())
}

// the reading the success work leaves under a key: a v3 counter or the legacy handler's minute object
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stored {
    Count(i64),
    Minute(MinuteCounter),
}

async fn stored(proxy: &Proxy, key: &str, like: &Stored) -> Option<Stored> {
    match like {
        Stored::Count(_) => count(proxy, key).await.map(Stored::Count),
        Stored::Minute(_) => minute_counter(proxy, key).await.map(Stored::Minute),
    }
}

// waits for the success work a reply hands to the server's tracker, by reading the key until it holds the expected value
pub(crate) async fn settles_to(proxy: &Proxy, key: &str, expected: Stored) {
    for _poll in 0..POLLS {
        if stored(proxy, key, &expected).await.as_ref() == Some(&expected) {
            return;
        }
        sleep(POLL).await;
    }
    assert_eq!(stored(proxy, key, &expected).await, Some(expected), "{key}");
}

pub(crate) async fn stop(proxy: &Proxy) {
    logging_wiring::Slot::wiring(&proxy.state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}
