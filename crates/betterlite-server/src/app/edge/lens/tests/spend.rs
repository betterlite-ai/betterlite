use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::routing::post;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::clickhouse::clickhouse_logging::context::LensAnalysis;
use betterlite_logging::clickhouse::clickhouse_logging::payload::CallbackKwargs;
use betterlite_logging::clickhouse::clickhouse_logging::row::{
    Projection, spend_log_row_from_payload,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::otel::proxy_runtime::slot::{
    enter_request_slot, request_slot_scope, seal_logging_context,
};
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_server_mcp::lens_billing::completion::ChatRunner as _;
use betterlite_server_mcp::lens_billing::internal_request::CHAT_PATH;
use chrono::Utc;
use indexmap::IndexMap;
use opentelemetry::Context;
use rstest::rstest;
use tokio::sync::OnceCell;

use super::{ANALYSIS, COMPLETION, analysis_request, identity};
use crate::app::edge::lens::billing::Identities;
use crate::app::edge::lens::chat::LoopbackChat;
use crate::app::edge::lens::{inference, routes_state};
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::failure_logging::tests::request_state;
use crate::app::inference::success_logging::{SuccessExit, chat_reply};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

#[test]
fn lens_overlapping_worker_requests_have_independent_analysis_scopes() {
    let server = state_for(&empty_config());
    let routes = routes_state(&server).unwrap();
    let calls = server.chat_calls().unwrap();
    let first = inference(&server, &routes, Router::new(), Arc::clone(&calls.counter));
    let second = first.clone();
    let earlier = first.lens_analysis.lens_analysis();
    assert!(!second.lens_analysis.is_lens_analysis());
    let later = second.lens_analysis.lens_analysis();
    drop(earlier);
    assert!(!first.lens_analysis.is_lens_analysis());
    assert!(second.lens_analysis.is_lens_analysis());
    drop(later);
    assert!(!second.lens_analysis.is_lens_analysis());
}

#[derive(Default)]
struct SpendProbe {
    lens: LensAnalysis,
    success: OnceCell<String>,
    failure: OnceCell<String>,
}

impl SpendProbe {
    fn metadata(&self, supplied: &str) -> String {
        let payload = serde_json::from_str(supplied).unwrap();
        let projection = Projection {
            payload: &payload,
            kwargs: &CallbackKwargs::default(),
            message_logging_disabled: true,
            lens: &self.lens,
        };
        spend_log_row_from_payload(projection).metadata
    }
}

#[async_trait]
impl CallbackLogger for SpendProbe {
    fn callback_name(&self) -> &'static str {
        "lens_spend_probe"
    }

    async fn async_log_success_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.success.set(self.metadata("{}")).unwrap();
        Ok(())
    }

    async fn async_log_failure_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.failure.set(self.metadata("{}")).unwrap();
        Ok(())
    }
}

type Capture = Arc<Mutex<Option<Arc<Mutex<LoggingState>>>>>;

async fn capture(
    State((saved, status)): State<(Capture, StatusCode)>,
    Extension(server): Extension<Arc<ServerState>>,
) -> (StatusCode, &'static str) {
    let exit = FailureExit::for_server(&server).unwrap();
    *saved.lock().unwrap() = Some(request_state(&exit, "{}"));
    (status, COMPLETION)
}

pub(super) fn register<T: CallbackLogger + 'static>(server: &ServerState, probe: &Arc<T>) {
    let registered = server.shared.callbacks.write().unwrap().register(
        CallbackIdentity {
            class_name: probe.callback_name().to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(Arc::<T>::clone(probe)),
        CallbackList::Callbacks,
    );
    assert_eq!(registered, Registration::Registered);
}

fn runner_for(probe: &Arc<SpendProbe>, saved: Capture, status: StatusCode) -> LoopbackChat {
    let server = state_for(&empty_config());
    register(&server, probe);
    LoopbackChat {
        chat: Router::new()
            .route(CHAT_PATH, post(capture))
            .with_state((saved, status)),
        server,
        identities: Arc::new(Identities::default()),
    }
}

// Dispatch after the analysis has returned, when neither its future nor its caller can supply a marker.
#[rstest]
#[case::answered(StatusCode::OK)]
#[case::refused(StatusCode::TOO_MANY_REQUESTS)]
#[tokio::test]
async fn lens_spend_rows_keep_the_analysis_scope_on_the_logging_thread(#[case] status: StatusCode) {
    let probe = Arc::new(SpendProbe::default());
    let saved = Arc::new(Mutex::new(None));
    let runner = runner_for(&probe, Arc::clone(&saved), status);
    let request = analysis_request();
    runner.identities.park(&request, identity("analysis-key"));
    let (parent, answer) = request_slot_scope(async {
        seal_logging_context(Context::current());
        runner.run(&request, &ANALYSIS).await
    })
    .await;
    assert_eq!(answer.is_ok(), status.is_success());
    let logged = saved.lock().unwrap().take().unwrap();
    let server = &runner.server;
    let seen = if status.is_success() {
        let exit = SuccessExit::for_server(server).unwrap();
        let reply = chat_reply(COMPLETION.as_bytes(), Utc::now().fixed_offset()).unwrap();
        exit.log_full_reply(&logged, reply);
        &probe.success
    } else {
        let exit = FailureExit::for_server(server).unwrap();
        let error = ProxyHookError::Other("refused".to_owned());
        exit.logging(&logged)
            .async_failure_handler(&error, "")
            .await;
        &probe.failure
    };
    drain_tasks(server).await;
    assert_eq!(seen.get().unwrap(), r#"{"litellm_lens_internal":true}"#);
    enter_request_slot(Some(parent), async {
        let forged = r#"{"metadata":{"litellm_lens_internal":true}}"#;
        assert_eq!(probe.metadata(forged), r#"{"litellm_lens_internal":false}"#);
    })
    .await;
}
