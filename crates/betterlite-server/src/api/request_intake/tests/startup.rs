#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_logging::logging_service_events::pipeline::PipelineError;
use betterlite_server_management::python_hooks::PythonHooks;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::net::TcpListener;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::server::chat_setup::chat_executor;
use crate::server::inputs::{ServerInputs, StartupOutputs};
use crate::server::listener::ListenerOptions;
use crate::server::shared_state::shared_from_process;
use crate::server::tests::run_with_listener;
use crate::server::{ServerError, application};

#[tokio::test]
async fn intake_service_requires_valid_logging() {
    let lookup = BTreeMap::from([(String::from("LITELLM_LOG"), String::from("invalid"))]);
    let config = ConfigLoader { lookup }
        .load("general_settings:\n  disable_budget_reservation: true\n")
        .expect("config");
    let chat =
        chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).expect("executor");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let startup = StartupOutputs::in_memory(&chat.model_cost).expect("startup outputs");
    let inputs = ServerInputs {
        config,
        chat,
        host: "127.0.0.1".to_owned(),
        port: 0,
        listener: ListenerOptions::default(),
        startup,
    };
    let error = run_with_listener(inputs, listener)
        .await
        .expect_err("invalid logging must stop startup");
    assert!(matches!(
        error,
        ServerError::Logging(PipelineError::LogLevel(_))
    ));
}

#[tokio::test]
async fn intake_application_keeps_server_routes() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .expect("config");
    let chat =
        chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).expect("executor");
    let tasks = TaskTracker::new();
    let shared = shared_from_process(&config, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    let (app, _state) = application(&config, chat, shared, &tasks)
        .await
        .expect("application");
    let request = Request::get("/health/liveliness")
        .body(Body::empty())
        .expect("request");
    let response = app.oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    tasks.close();
    tasks.wait().await;
}
