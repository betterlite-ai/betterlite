#![cfg(test)]

mod providers;
mod streams;
mod transcribe;
mod upstream;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use self::upstream::Upstream;
use crate::passthrough::route_registration::{
    PassThroughEndpoint, initialize_pass_through_endpoints,
};
use crate::passthrough_runtime::PassThroughRuntime;
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::inputs::StartupOutputs;
use crate::server::shared_state::shared_from_startup;
use crate::server::steps::stop_logging;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

const AUTH: &str = "Bearer sk-b102-master";
const CONFIGURED: &str = r#"{"path":"/oracle-cost","target":"https://cost.test/v1/projects/oracle/locations/us-central1/publishers/anthropic/models/claude-3-5-sonnet-20240620:streamRawPredict","auth":true}"#;

#[derive(Debug, Eq, PartialEq)]
struct Charge {
    prompt: i64,
    completion: i64,
    total: i64,
    cost: Decimal,
}

#[derive(Default)]
struct Recorder {
    successes: Mutex<Vec<Charge>>,
}

#[async_trait]
impl CallbackLogger for Recorder {
    fn callback_name(&self) -> &'static str {
        "pass_through_recorder"
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let payload = &event.payload;
        let charge = Charge {
            prompt: payload.prompt_tokens,
            completion: payload.completion_tokens,
            total: payload.total_tokens,
            cost: payload.response_cost,
        };
        self.successes.lock().unwrap().push(charge);
        Ok(())
    }
}

fn environment() -> BTreeMap<String, String> {
    [
        ("OPENAI_API_KEY", "upstream-openai"),
        ("OPENAI_API_BASE", "https://api.openai.com"),
        ("ANTHROPIC_API_KEY", "upstream-anthropic"),
        ("ANTHROPIC_API_BASE", "https://api.anthropic.com"),
        ("GEMINI_API_KEY", "upstream-gemini"),
        (
            "GEMINI_API_BASE",
            "https://generativelanguage.googleapis.com",
        ),
        ("AWS_REGION", "us-east-1"),
        ("AWS_ACCESS_KEY_ID", "fixture-access"),
        ("AWS_SECRET_ACCESS_KEY", "fixture-secret"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect()
}

fn configured(lookup: &BTreeMap<String, String>, inject: bool) -> Config {
    let source = format!(
        "general_settings:\n  master_key: sk-b102-master\n  pass_through_endpoints:\n    - {CONFIGURED}\nlitellm_settings:\n  include_cost_in_streaming_usage: {inject}"
    );
    ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(&source)
    .unwrap()
}

fn record(startup: &StartupOutputs) -> Arc<Recorder> {
    let sink = Arc::new(Recorder::default());
    let identity = CallbackIdentity {
        class_name: sink.callback_name().to_owned(),
        attributes: IndexMap::new(),
    };
    let logger = CallbackSink::Logger(Arc::<Recorder>::clone(&sink));
    let registration =
        startup
            .callbacks
            .write()
            .unwrap()
            .register(identity, logger, CallbackList::Success);
    assert_eq!(registration, Registration::Registered);
    sink
}

struct App {
    router: Router,
    state: Arc<ServerState>,
    upstream: Upstream,
    recorder: Arc<Recorder>,
    tasks: TaskTracker,
}

impl App {
    async fn boot(inject: bool) -> Self {
        let tasks = TaskTracker::new();
        let (lookup, config, mut chat, startup) = tasks
            .spawn_blocking(move || {
                let lookup = environment();
                let config = configured(&lookup, inject);
                let chat = chat_executor(&config, &lookup, StdRng::seed_from_u64(102)).unwrap();
                let startup = StartupOutputs::in_memory(&chat.model_cost).unwrap();
                (lookup, config, chat, startup)
            })
            .await
            .unwrap();
        let upstream = Upstream::start(&mut chat.client).await;
        *startup.live_secrets.environment.lock().await = lookup;
        let credentials = &startup.config_sync.pass_through.credentials;
        credentials.write().unwrap().secrets = startup.live_secrets.clone();
        let recorder = record(&startup);
        let shared = shared_from_startup(&config, &chat, startup, &tasks, false)
            .await
            .unwrap();
        let endpoint: PassThroughEndpoint = serde_json::from_str(CONFIGURED).unwrap();
        initialize_pass_through_endpoints(
            &shared.config_sync.pass_through.routes,
            &[endpoint],
            None,
            &shared.secrets,
            &shared.environment,
        )
        .await
        .unwrap();
        let (router, state) = Box::pin(application(&config, chat, shared, &tasks))
            .await
            .unwrap();
        Self {
            router,
            state,
            upstream,
            recorder,
            tasks,
        }
    }

    fn runtime(&self) -> &Arc<PassThroughRuntime> {
        let runtime = self.state.shared.pass_through_logging.get().unwrap();
        assert!(TaskTracker::ptr_eq(
            &runtime.tasks,
            &self.state.shared.http.tracker
        ));
        assert!(Arc::ptr_eq(
            &runtime.success,
            &Slot::wiring(&self.state).unwrap().success
        ));
        runtime
    }

    async fn send(&self, request: Request<Body>) -> Response {
        let response = self.router.clone().oneshot(request).await.unwrap();
        assert!(
            response.headers().contains_key("x-litellm-call-id"),
            "{response:?}"
        );
        response
    }

    async fn post(&self, path: &str, body: &'static str) -> Response {
        let request = Request::post(path)
            .header(header::AUTHORIZATION, AUTH)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        self.send(request).await
    }

    async fn drain(&mut self) {
        let shared = &self.state.shared;
        shared.shutdown.start_shutdown();
        self.tasks.close();
        self.tasks.wait().await;
        let keys = &self.state.auth_key_lookup.tasks;
        keys.close();
        keys.wait().await;
        shared.http.drain(Duration::from_secs(5)).await.unwrap();
        if shared.pass_through_logging.get().is_some() {
            let runtime = self.runtime();
            assert!(runtime.workers_stopped.get().is_some());
            assert!(runtime.tasks.is_empty());
        }
        stop_logging(&self.state).await.unwrap();
        self.upstream.finish().await;
    }

    async fn shutdown(&mut self, expected: &[Charge]) {
        self.drain().await;
        if let Some(runtime) = self.state.shared.pass_through_logging.get() {
            let stats = runtime.worker.stats();
            assert_eq!(stats.accepted, expected.len());
            assert_eq!(stats.completed, expected.len());
        }
        let charges = self.recorder.successes.lock().unwrap();
        assert_eq!(charges.len(), expected.len(), "{charges:?}");
        for charge in expected {
            assert!(
                charges.contains(charge),
                "missing {charge:?} from {charges:?}"
            );
        }
    }
}

async fn success_body(response: Response) -> Bytes {
    let status = response.status();
    let body = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body:?}");
    body
}

#[derive(Clone, Copy)]
enum Scenario {
    Providers,
    UpstreamError,
    Bytes,
    Disconnect,
    Inject,
    Disabled,
    Unpriceable,
    Transcribe,
    Configuration,
}

#[rstest]
#[case::providers(Scenario::Providers)]
#[case::upstream_error(Scenario::UpstreamError)]
#[case::byte_relay(Scenario::Bytes)]
#[case::disconnect(Scenario::Disconnect)]
#[case::injected_cost(Scenario::Inject)]
#[case::disabled_cost(Scenario::Disabled)]
#[case::unpriceable(Scenario::Unpriceable)]
#[case::transcribe(Scenario::Transcribe)]
#[case::configuration(Scenario::Configuration)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_app_behavior(#[case] scenario: Scenario) {
    let exercise = async {
        let enabled = matches!(scenario, Scenario::Inject | Scenario::Unpriceable);
        let mut app = App::boot(enabled).await;
        match scenario {
            Scenario::Providers => providers::successes(&mut app).await,
            Scenario::UpstreamError => providers::failure(&mut app).await,
            Scenario::Bytes => providers::bytes(&mut app).await,
            Scenario::Disconnect => streams::disconnect(&mut app).await,
            Scenario::Inject | Scenario::Disabled | Scenario::Unpriceable => {
                streams::configured(&mut app, scenario).await;
            }
            Scenario::Transcribe => transcribe::billing(&mut app).await,
            Scenario::Configuration => providers::configuration(&mut app).await,
        }
    };
    timeout(Duration::from_secs(45), Box::pin(exercise))
        .await
        .unwrap();
}
