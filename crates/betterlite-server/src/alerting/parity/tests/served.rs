use std::collections::BTreeMap;
use std::ops::Add as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::batch::logger::FLUSH_INTERVAL_VARIABLE;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_openai::chat::execution::ChatExecutor;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::time::{Instant, timeout};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::support::Webhook;
use crate::app::start;
use crate::proxy_logging::state::values::update_values;
use crate::proxy_logging::state::{ProxyLogging, ProxyLoggingParts, ProxyLoggingUpdate};
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::server::steps::stop_logging;
use crate::state::ServerState;
use crate::state::shared::Shared;

pub(super) const MASTER_KEY: &str = "sk-parity-master";
pub(super) const DEPLOYMENT_ID: &str = "parity-deployment";
pub(super) const CHAT_PATH: &str = "/v1/chat/completions";
pub(super) const HELLO: &str =
    r#"{"model":"parity-chat","messages":[{"role":"user","content":"Say hello."}]}"#;
pub(super) const ANSWER: &str = r#"{"id":"chatcmpl-parity","object":"chat.completion","created":1700000000,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"Hello."},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;
// 2023-11-14T22:13:20Z, the runtime's time.time() until a test moves it
pub(super) const START: f64 = 1_700_000_000.0_f64;
pub(super) const START_TIMESTAMP: &str = "22:13:20";
const REQUEST_WAIT: Duration = Duration::from_secs(10_u64);
const SHUTDOWN_WAIT: Duration = Duration::from_secs(10_u64);
const MAX_ANSWER: usize = 0x0010_0000_usize;
// two and a half rounds of the one second periodic flush
pub(super) const FLUSH_ROUNDS: Duration = Duration::from_millis(2_500_u64);

// how the runtime's time.time() moves after a test sets it
pub(super) enum Pace {
    Held,
    // with Tokio's clock, so a paused test moves the epoch with every timer it advances
    Elapsing,
}

// every alert timestamp, digest window and hanging request age reads this clock
pub(super) struct EpochClock {
    base: AtomicU64,
    origin: Mutex<Instant>,
    elapsing: AtomicBool,
}

impl EpochClock {
    pub(super) fn read(&self) -> f64 {
        let base = f64::from_bits(self.base.load(Ordering::SeqCst));
        if !self.elapsing.load(Ordering::SeqCst) {
            return base;
        }
        let origin = *self.origin.lock().unwrap_or_else(PoisonError::into_inner);
        base.add(origin.elapsed().as_secs_f64())
    }
}

pub(super) struct Served {
    pub(super) router: Router,
    pub(super) state: Arc<ServerState>,
    pub(super) clock: Arc<EpochClock>,
    // ProxyLogging's tracker: the periodic flush and the hanging request records run on it
    pub(super) logging_tasks: TaskTracker,
    server_tasks: TaskTracker,
}

pub(super) struct Answer {
    pub(super) status: StatusCode,
    pub(super) text: String,
}

impl Served {
    pub(super) fn set_clock(&self, seconds: f64, pace: Pace) {
        let clock = &self.clock;
        *clock.origin.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        clock.base.store(seconds.to_bits(), Ordering::SeqCst);
        let elapsing = matches!(pace, Pace::Elapsing);
        clock.elapsing.store(elapsing, Ordering::SeqCst);
    }

    // the lifespan's order: the app's jobs drain with the state alive, then the logging pipeline stops and the runtime's loops end
    pub(super) async fn shutdown(self) {
        let Self {
            state,
            logging_tasks,
            server_tasks,
            ..
        } = self;
        server_tasks.close();
        timeout(SHUTDOWN_WAIT, server_tasks.wait()).await.unwrap();
        timeout(SHUTDOWN_WAIT, stop_logging(&state))
            .await
            .unwrap()
            .unwrap();
        logging_tasks.close();
        timeout(SHUTDOWN_WAIT, logging_tasks.wait()).await.unwrap();
        drop(state);
    }
}

// the process environment, with a one second periodic flush so a test sees it run and the shutdown waits at most that long for the loop
fn variables(environment: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut variables: BTreeMap<String, String> = environment
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    variables
        .entry(FLUSH_INTERVAL_VARIABLE.to_owned())
        .or_insert_with(|| "1".to_owned());
    variables
}

// the Shared the lifespan builds, with ProxyLogging over the process environment, the test's clock and its own tracker
fn shared_values(
    config: &Config,
    chat: &ChatExecutor,
    variables: BTreeMap<String, String>,
    clock: &Arc<EpochClock>,
    tasks: &TaskTracker,
) -> Shared {
    let client = chat.client.clone();
    let model_cost = Arc::clone(&chat.model_cost);
    let mut values = shared(Arc::clone(&model_cost), client.clone(), variables.clone()).unwrap();
    let reading = Arc::clone(clock);
    let parts = ProxyLoggingParts::new(
        Arc::new(variables),
        client,
        Arc::new(move || reading.read()),
        tasks.clone(),
        model_cost,
    );
    let logging = ProxyLogging::new(Arc::clone(&values.auth_cache), false, parts).unwrap();
    values.proxy_logging = Arc::new(logging);
    // LITELLM_MAX_CALLBACKS sizes every list, as LiteLLM's logging_callback_manager reads it
    let capacity = config.sections.callback_settings.max_callbacks;
    values.callbacks = Arc::new(RwLock::new(CallbackRegistry::new(capacity)));
    values
}

// application() and app::start over one Shared, after the lifespan's load_config
pub(super) async fn served(yaml: &str, environment: &[(&str, &str)]) -> Served {
    let variables = variables(environment);
    let config = ConfigLoader {
        lookup: variables.clone(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &variables, StdRng::seed_from_u64(1_u64)).unwrap();
    let clock = Arc::new(EpochClock {
        base: AtomicU64::new(START.to_bits()),
        origin: Mutex::new(Instant::now()),
        elapsing: AtomicBool::new(false),
    });
    let logging_tasks = TaskTracker::new();
    let values = shared_values(&config, &chat, variables, &clock, &logging_tasks);
    load_config(&config, &values);
    let server_tasks = TaskTracker::new();
    let (router, state) = application(&config, chat, Arc::new(values), &server_tasks)
        .await
        .unwrap();
    start(&state).await.unwrap();
    Served {
        router,
        state,
        clock,
        logging_tasks,
        server_tasks,
    }
}

// _load_alerting_settings before application(): general_settings' alerting, threshold and types reach update_values, then the Router is installed
fn load_config(config: &Config, values: &Shared) {
    let alerts = &config.sections.alert_settings;
    if !alerts.alerting.is_empty() {
        let names = serde_json::to_string(&alerts.alerting).unwrap();
        let update = ProxyLoggingUpdate {
            alerting: Some(serde_json::from_str::<Vec<AlertDestination>>(&names).unwrap()),
            alerting_threshold: Some(alerts.alerting_threshold_seconds),
            alert_types: Some(alerts.alert_types.clone()),
            alerting_args: None,
            alert_to_webhook_url: None,
            alert_type_config: None,
            redis_cache: None,
        };
        update_values(&values.proxy_logging, update).unwrap();
    }
    let installed = values
        .router
        .install_from_config(config, false, RouterConstruction::default())
        .unwrap();
    assert!(installed);
}

pub(super) async fn send(served: &Served, method: Method, path: &str, body: &str) -> Answer {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let answered = served.router.clone().oneshot(request);
    let response = timeout(REQUEST_WAIT, answered).await.unwrap().unwrap();
    let status = response.status();
    let read = to_bytes(response.into_body(), MAX_ANSWER);
    let bytes = timeout(REQUEST_WAIT, read).await.unwrap().unwrap();
    Answer {
        status,
        text: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

// one deployment behind the provider fixture; a single deployment group never cools down
pub(super) fn chat_config(provider: &Webhook) -> String {
    format!(
        "general_settings:\n  master_key: sk-parity-master\n  alerting: [slack]\nmodel_list:\n  - model_name: parity-chat\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {}/v1\n      api_key: provider-key\n    model_info:\n      id: {DEPLOYMENT_ID}\nrouter_settings:\n  num_retries: 0\n",
        provider.base
    )
}
