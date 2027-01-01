use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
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
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::support::Webhook;
use crate::app::start;
use crate::proxy_logging::state::values::update_values;
use crate::proxy_logging::state::{ProxyLogging, ProxyLoggingParts, ProxyLoggingUpdate};
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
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
const MAX_ANSWER: usize = 1_048_576_usize;
// two and a half rounds of the one second periodic flush
pub(super) const FLUSH_ROUNDS: Duration = Duration::from_millis(2_500_u64);

pub(super) struct Served {
    pub(super) router: Router,
    pub(super) state: Arc<ServerState>,
    epoch: Arc<AtomicU64>,
    server_tasks: TaskTracker,
    logging_tasks: TaskTracker,
}

pub(super) struct Answer {
    pub(super) status: StatusCode,
    pub(super) text: String,
}

impl Served {
    // every alert timestamp, digest window and hanging request age reads this clock
    pub(super) fn set_clock(&self, seconds: f64) {
        self.epoch.store(seconds.to_bits(), Ordering::SeqCst);
    }

    // the runtime's flush loop checks its tracker after each flush interval; the server tracker holds the app's jobs, which only the lifespan stops
    pub(super) async fn shutdown(self) {
        let Self {
            server_tasks,
            logging_tasks,
            ..
        } = self;
        server_tasks.close();
        logging_tasks.close();
        timeout(SHUTDOWN_WAIT, logging_tasks.wait()).await.unwrap();
    }
}

// application() and app::start over one Shared, with the ProxyLogging the lifespan builds over the process environment
pub(super) async fn served(yaml: &str, environment: &[(&str, &str)]) -> Served {
    let mut variables: BTreeMap<String, String> = environment
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    // a one second periodic flush, so a test sees it run and the shutdown waits at most that long for the loop
    variables
        .entry(FLUSH_INTERVAL_VARIABLE.to_owned())
        .or_insert_with(|| "1".to_owned());
    let config = ConfigLoader {
        lookup: variables.clone(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &variables, StdRng::seed_from_u64(1_u64)).unwrap();
    let client = chat.client.clone();
    let model_cost = Arc::clone(&chat.model_cost);
    let mut values = shared(Arc::clone(&model_cost), client.clone(), variables.clone()).unwrap();
    let epoch = Arc::new(AtomicU64::new(START.to_bits()));
    let reading = Arc::clone(&epoch);
    let logging_tasks = TaskTracker::new();
    let parts = ProxyLoggingParts::new(
        Arc::new(variables),
        client,
        Arc::new(move || f64::from_bits(reading.load(Ordering::SeqCst))),
        logging_tasks.clone(),
        model_cost,
    );
    let logging = ProxyLogging::new(Arc::clone(&values.auth_cache), false, parts).unwrap();
    values.proxy_logging = Arc::new(logging);
    // LITELLM_MAX_CALLBACKS sizes every list, as LiteLLM's logging_callback_manager reads it
    let capacity = config.sections.callback_settings.max_callbacks;
    values.callbacks = Arc::new(RwLock::new(CallbackRegistry::new(capacity)));
    load_config(&config, &values);
    let server_tasks = TaskTracker::new();
    let (router, state) = application(&config, chat, Arc::new(values), &server_tasks)
        .await
        .unwrap();
    start(&state).await.unwrap();
    Served {
        router,
        state,
        epoch,
        server_tasks,
        logging_tasks,
    }
}

// the lifespan's load_config before application(): general_settings.alerting reaches update_values, then the Router is installed
fn load_config(config: &Config, values: &Shared) {
    let alerting = &config.sections.alert_settings.alerting;
    if !alerting.is_empty() {
        let names = serde_json::to_string(alerting).unwrap();
        let update = ProxyLoggingUpdate {
            alerting: Some(serde_json::from_str::<Vec<AlertDestination>>(&names).unwrap()),
            alerting_threshold: None,
            alert_types: None,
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
