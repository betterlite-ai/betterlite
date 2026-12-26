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
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use tracing::Level;
use tracing::subscriber::set_default;
use tracing_subscriber::fmt::MakeWriter;

use super::{mount, mount_public, start, wrap};
use crate::app::callbacks::hooks::HookError;
use crate::app::inference::router_calls::router_calls;
use crate::proxy_logging::adapters::limiter::loggers::logger_identity;
use crate::proxy_logging::startup::PROXY_HOOKS;
use crate::proxy_logging::state::callbacks::{callbacks, get_proxy_hook};
use crate::routes::tests::{empty_config, router, state_for};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::server::{ServerError, application as build_application};
use crate::state::{ServerState, logging_wiring};

#[must_use]
pub(crate) fn master_key_config() -> Config {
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
    let calls = router_calls(&state).unwrap();
    let route = Router::new().route("/through", get(|| async { "ok" }));
    assert_eq!(
        status_through(mount(route.clone(), &state, &calls)).await,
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
    application_state(config).await.unwrap()
}

async fn application_state(config: &Config) -> Result<Arc<ServerState>, ServerError> {
    let chat = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let values = shared(
        Arc::clone(&chat.bundled_catalog),
        chat.client.clone(),
        BTreeMap::new(),
    )?;
    let (_router, state) =
        build_application(config, chat, Arc::new(values), &TaskTracker::new()).await?;
    Ok(state)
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
    let state = started_state(&empty_config()).await;
    let logging = &state.shared.proxy_logging;
    assert!(get_proxy_hook(logging, "parallel_request_limiter").is_none());
    start(&state).await.unwrap();
    let active = callbacks(logging).await;
    assert!(
        PROXY_HOOKS
            .iter()
            .copied()
            .all(|(name, requires_database)| {
                let hook = get_proxy_hook(logging, name);
                if requires_database {
                    return hook.is_none();
                }
                let Some(installed) = hook else {
                    return false;
                };
                active
                    .iter()
                    .filter(|built| Arc::ptr_eq(built, &installed))
                    .count()
                    == 1
            })
    );
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

#[tokio::test]
async fn application_stops_on_an_uninstalled_callback_before_start() {
    let config = loaded("litellm_settings:\n  callbacks: [wandb]\n");
    let Err(error) = application_state(&config).await else {
        panic!("wandb has no installed adapter");
    };
    assert!(error.to_string().contains("wandb"));
    let ServerError::CallbackLoggers(RegistryError::UnavailableAdapter { name }) = error else {
        panic!("unexpected startup error: {error}");
    };
    assert_eq!(name, "wandb");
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
        "litellm_settings:\n  callbacks: [vector_store_pre_call_hook]\n",
    ))
    .await;
    let error = start(&state).await.unwrap_err();
    let ServerError::Hooks(HookError::Registry(RegistryError::UnavailableAdapter { name })) = error
    else {
        panic!("the hook name has no built arm: {error}");
    };
    assert_eq!(name, "vector_store_pre_call_hook");
}

#[tokio::test]
async fn application_fills_the_success_registry_through_the_resolver() {
    let state = started_state(&loaded("litellm_settings:\n  callbacks: [prometheus]\n")).await;
    let wiring = logging_wiring::Slot::wiring(&state).unwrap();
    let classes: Vec<String> = wiring
        .success
        .registry
        .read()
        .unwrap()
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
    assert!(
        wiring
            .success
            .registry
            .read()
            .unwrap()
            .failure_counter()
            .is_some()
    );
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
#[case::unavailable("wandb", true)]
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
    let wiring = logging_wiring::Slot::wiring(&state).unwrap();
    let installed = wiring
        .success
        .registry
        .read()
        .unwrap()
        .list_identities(CallbackList::Service)
        .iter()
        .any(|entry| entry.class_name == name);
    assert_eq!(installed, !warned);
    let logs = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    let line = format!("service_callback={name}");
    assert_eq!(
        logs.lines()
            .filter(
                |logged| logged.contains("service callback is not installed")
                    && logged.contains(&line)
            )
            .count(),
        usize::from(warned)
    );
    wiring.pipeline.stop().await;
}
