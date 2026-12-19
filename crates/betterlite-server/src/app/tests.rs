#![cfg(test)]

use std::collections::BTreeMap;
use std::io::{Result as IoResult, Write};
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::Body;
use axum::http::header::AUTHORIZATION;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_server_management::python_hooks::PythonHooks;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use tracing::Level;
use tracing::subscriber::set_default;
use tracing_subscriber::fmt::MakeWriter;

use super::{mount, mount_public, start, wrap};
use crate::proxy_logging::adapters::limiter::loggers::logger_identity;
use crate::routes::router;
use crate::routes::tests::{empty_config, state_for};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared_from_process;
use crate::server::{ServerError, application};
use crate::state::{ServerState, logging_wiring};

#[must_use]
fn master_key_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-master\n")
    .unwrap()
}

async fn status_through(router: Router) -> StatusCode {
    router
        .oneshot(Request::get("/through").body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn aggregator_keeps_area_routes_behind_auth() {
    let application = router(
        state_for(&master_key_config()),
        Router::new(),
        Router::new(),
    );
    let refused = application
        .clone()
        .oneshot(
            Request::get("/global/activity/cache_hits")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    let allowed = application
        .oneshot(
            Request::get("/global/activity/cache_hits")
                .header(AUTHORIZATION, "Bearer sk-master")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(allowed.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn aggregator_stubs_pass_router_through() {
    let state = state_for(&empty_config());
    let route = Router::new().route("/through", get(|| async { "ok" }));
    assert_eq!(
        status_through(mount(route.clone(), &state)).await,
        StatusCode::OK
    );
    assert_eq!(
        status_through(mount_public(route.clone(), &state)).await,
        StatusCode::OK
    );
    assert_eq!(status_through(wrap(route, &state)).await, StatusCode::OK);
}

// a state as application() builds it, so init_callbacks finds the limiter and the builtin hooks installed
pub(crate) async fn started_state(config: &Config) -> Arc<ServerState> {
    let chat = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_process(config, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    let (_router, state) = application(config, chat, shared, &TaskTracker::new())
        .await
        .unwrap();
    state
}

fn loaded(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

#[tokio::test]
async fn aggregator_start_completes() {
    start(&started_state(&empty_config()).await).await.unwrap();
}

#[tokio::test]
async fn start_without_the_builtin_hooks_names_the_missing_hook() {
    let error = start(&state_for(&empty_config())).await.unwrap_err();
    let ServerError::CallbackLoggers(RegistryError::UnavailableAdapter { name }) = error else {
        panic!("init_callbacks refuses a state without its hooks: {error}");
    };
    assert_eq!(name, "parallel_request_limiter");
}

#[tokio::test]
async fn start_stops_on_a_configured_hook_name_naming_it() {
    let state = started_state(&loaded(
        "litellm_settings:\n  callbacks: [dynamic_rate_limiter]\n",
    ))
    .await;
    let error = start(&state).await.unwrap_err();
    let ServerError::CallbackLoggers(RegistryError::UnavailableAdapter { name }) = error else {
        panic!("the hook name has no built arm: {error}");
    };
    assert_eq!(name, "dynamic_rate_limiter");
}

#[tokio::test]
async fn application_fills_the_success_registry_through_the_resolver() {
    let state = started_state(&loaded("litellm_settings:\n  callbacks: [prometheus]\n")).await;
    let wiring = logging_wiring::Slot::wiring(&state).unwrap();
    let registry = &wiring.success.registry;
    let classes: Vec<String> = registry
        .list_identities(CallbackList::Callbacks)
        .iter()
        .map(|identity| identity.class_name.clone())
        .collect();
    let limiter = logger_identity("success").class_name;
    assert_eq!(
        classes,
        [
            "_PROXY_VirtualKeyModelMaxBudgetLimiter".to_owned(),
            "prometheus".to_owned(),
            limiter.clone(),
            limiter,
            "_PROXY_MaxBudgetPerSessionHandler".to_owned(),
            "PromptCacheObserver".to_owned(),
        ]
    );
    assert!(registry.failure_counter().is_some());
    assert!(state.shared.proxy_logging.skills_hook().is_some());
    wiring.pipeline.stop().await;
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> IoResult<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

#[rstest]
#[case::no_logger("generic_api", true)]
#[case::built_logger("pagerduty", false)]
#[tokio::test]
async fn application_warns_for_a_service_callback_it_builds_no_logger_for(
    #[case] name: &str,
    #[case] warned: bool,
) {
    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(Level::WARN)
        .with_writer(buffer.clone())
        .finish();
    let guard = set_default(subscriber);
    let config = loaded(&format!(
        "litellm_settings:\n  service_callback: [{name}]\n"
    ));
    let state = started_state(&config).await;
    drop(guard);
    let logs = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    let line = format!("service_callback={name}");
    assert_eq!(
        logs.lines().any(
            |logged| logged.contains("service callback is not installed") && logged.contains(&line)
        ),
        warned
    );
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}
