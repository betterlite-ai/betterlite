use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_logging::logging_state::types::DynamicCallbacks;
use betterlite_logging::passthrough_stream_lifecycle::failure::{
    StreamFailure, StreamFailureDispatch as _,
};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::DateTime;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use crate::app::pass_through::ports::logging::HooksAdapter;
use crate::app::pass_through::routes::deps::failure::RuntimeFailureDispatch;
use crate::app::pass_through::routes::deps::handler::{HandlerParts, pass_through_handler};
use crate::app::pass_through::routes::deps::logging::PassThroughLogs;
use crate::app::pass_through::routes::deps::pool::SharedClientPool;
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::app::pass_through::routes::deps::{PassThroughState, shared_credentials};
use crate::pass_through_lifecycle::request_prep::logging::{
    LoggingObjectFactory as _, LoggingObjectSpec, PassThroughLoggingObject,
};
use crate::pass_through_lifecycle::request_prep::prepare::PassThroughClientPool as _;
use crate::passthrough::callbacks::{TRUSTED_CALLBACK_VARS_FIELD, TeamCallbackWiring};
use crate::proxy_logging::failure_ports::runtime::failure_runtime;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

const PUBLIC_KEY: &str = "pk-team";

fn server_state() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    state_for(&config)
}

fn created(team: &TeamCallbackWiring) -> Arc<PassThroughLoggingObject> {
    let state = server_state();
    let logs = PassThroughLogs {
        success: Arc::clone(&Slot::wiring(&state).unwrap().success),
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    };
    let spec = LoggingObjectSpec {
        model: "gpt-4o",
        message: r#"{"model": "gpt-4o"}"#,
        stream: false,
        call_type: "pass_through_endpoint",
        start_time: DateTime::from_timestamp(0, 0).unwrap().fixed_offset(),
        call_id: "call-1",
        function_id: "1245",
        team_callbacks: team,
    };
    logs.create(&spec).unwrap()
}

// The kwargs _resolve_team_callback_wiring builds from one callback var
fn team_kwargs() -> IndexMap<String, Json> {
    let mut vars = IndexMap::new();
    vars.insert(
        "langfuse_public_key".to_owned(),
        Json::Text(PUBLIC_KEY.to_owned()),
    );
    let mut kwargs = vars.clone();
    kwargs.insert(TRUSTED_CALLBACK_VARS_FIELD.to_owned(), Json::Object(vars));
    kwargs.insert("metadata".to_owned(), Json::Object(IndexMap::new()));
    kwargs.insert("model_info".to_owned(), Json::Object(IndexMap::new()));
    kwargs
}

#[tokio::test]
async fn pool_serves_every_timeout_from_the_shared_client() {
    let state = server_state();
    let pool = SharedClientPool {
        client: state.shared.http.clone(),
    };
    pool.client(Duration::from_secs(1)).unwrap();
    pool.client(Duration::from_secs(600)).unwrap();
}

#[tokio::test]
async fn logs_build_the_call_as_litellm_logging_does() {
    let team = TeamCallbackWiring {
        success_callbacks: Some(vec!["langfuse".to_owned()]),
        failure_callbacks: Some(vec!["datadog".to_owned()]),
        logging_kwargs: None,
    };
    let logging = created(&team);
    let read = logging
        .object
        .read(&mut |state| {
            (
                state.model.clone(),
                state.call_type.clone(),
                state.litellm_call_id.clone(),
                state.function_id.clone(),
                state.stream,
                state.dynamic_callbacks.clone(),
            )
        })
        .unwrap();
    let expected_callbacks = DynamicCallbacks {
        input: None,
        success: Some(vec!["langfuse".to_owned()]),
        async_success: None,
        failure: Some(vec!["datadog".to_owned()]),
        async_failure: None,
    };
    assert_eq!(
        read,
        (
            "gpt-4o".to_owned(),
            "pass_through_endpoint".to_owned(),
            "call-1".to_owned(),
            "1245".to_owned(),
            Some(false),
            expected_callbacks,
        )
    );
}

#[tokio::test]
async fn logs_start_with_no_passthrough_guardrails_config() {
    let logging = created(&TeamCallbackWiring::default());
    assert!(
        logging
            .passthrough_guardrails_config
            .lock()
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn logs_take_the_body_as_one_user_message() {
    let logging = created(&TeamCallbackWiring::default());
    let messages = logging
        .object
        .read(&mut |state| state.messages.clone())
        .unwrap();
    let mut message = IndexMap::new();
    message.insert("role".to_owned(), Json::Text("user".to_owned()));
    message.insert(
        "content".to_owned(),
        Json::Text(r#"{"model": "gpt-4o"}"#.to_owned()),
    );
    assert_eq!(messages, Some(vec![Json::Object(message)]));
}

#[tokio::test]
async fn logs_read_the_team_callback_vars_into_the_dynamic_params() {
    let team = TeamCallbackWiring {
        success_callbacks: Some(vec!["langfuse".to_owned()]),
        failure_callbacks: None,
        logging_kwargs: Some(team_kwargs()),
    };
    let logging = created(&team);
    let (params, trusted) = logging
        .object
        .read(&mut |state| {
            let stamped: Vec<(String, String)> = state
                .trusted_callback_vars
                .iter()
                .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
                .collect();
            (state.callback_dynamic_params.clone(), stamped)
        })
        .unwrap();
    assert_eq!(
        params.get("langfuse_public_key"),
        Some(&Json::Text(PUBLIC_KEY.to_owned()))
    );
    assert_eq!(
        trusted,
        vec![("langfuse_public_key".to_owned(), PUBLIC_KEY.to_owned())]
    );
}

fn upstream_failure() -> StreamFailure {
    StreamFailure::upstream(
        "APIConnectionError".to_owned(),
        "the upstream closed the stream".to_owned(),
        String::new(),
        Arc::new(io::Error::other("closed")),
    )
}

#[tokio::test]
async fn credentials_read_the_process_router_lock() {
    let state = server_state();
    let credentials = shared_credentials(&state);
    assert!(Arc::ptr_eq(
        &credentials.router,
        &state.shared.config_sync.pass_through.credentials
    ));
}

#[tokio::test]
async fn runtime_is_built_once_into_the_shared_slot() {
    let state = server_state();
    let wiring = Slot::wiring(&state).unwrap();
    let credentials = shared_credentials(&state);
    let first = shared_runtime(&state, &wiring, &credentials).unwrap();
    let second = shared_runtime(&state, &wiring, &credentials).unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert!(Arc::ptr_eq(
        state.shared.pass_through_logging.get().unwrap(),
        &first
    ));
}

#[tokio::test]
async fn handler_streams_through_the_shared_runtime() {
    let state = server_state();
    let wiring = Slot::wiring(&state).unwrap();
    let runtime = shared_runtime(&state, &wiring, &shared_credentials(&state)).unwrap();
    let failures = Arc::new(failure_runtime(&state).unwrap());
    let parts = HandlerParts {
        runtime: &runtime,
        wiring: &wiring,
        hooks: Arc::new(HooksAdapter {
            logging: Arc::clone(&state.shared.proxy_logging),
        }),
        failures: Arc::new(RuntimeFailureDispatch {
            runtime: Arc::clone(&failures),
        }),
        redactor: Arc::clone(&failures.redactor),
    };
    let handler = pass_through_handler(&state, parts);
    assert!(Arc::ptr_eq(&handler.deps.completion, &runtime.completion));
    assert!(Arc::ptr_eq(
        &handler.deps.streaming.router,
        &runtime.streaming.router
    ));
}

#[tokio::test]
async fn failure_dispatch_hands_the_state_back_to_its_slot() {
    let state = server_state();
    let dispatch = RuntimeFailureDispatch {
        runtime: Arc::new(failure_runtime(&state).unwrap()),
    };
    let logging = created(&TeamCallbackWiring::default());
    dispatch
        .dispatch_failure(Arc::clone(&logging.object), &upstream_failure())
        .await;
    let model = logging.object.read(&mut |held| held.model.clone());
    assert_eq!(model, Some("gpt-4o".to_owned()));
}

#[tokio::test]
async fn failure_dispatch_leaves_a_state_the_success_side_holds() {
    let state = server_state();
    let dispatch = RuntimeFailureDispatch {
        runtime: Arc::new(failure_runtime(&state).unwrap()),
    };
    let logging = created(&TeamCallbackWiring::default());
    let held = logging
        .object
        .slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    dispatch
        .dispatch_failure(Arc::clone(&logging.object), &upstream_failure())
        .await;
    assert!(
        logging
            .object
            .read(&mut |logged| logged.model.clone())
            .is_none()
    );
    assert!(held.is_some());
}

#[tokio::test]
async fn every_mount_shares_the_process_values() {
    let state = server_state();
    let first = PassThroughState::new(&state).unwrap();
    let second = PassThroughState::new(&state).unwrap();
    let process = &state.shared.config_sync.pass_through;
    assert!(Arc::ptr_eq(&first.runtime, &second.runtime));
    assert!(Arc::ptr_eq(&first.handler, &second.handler));
    assert!(Arc::ptr_eq(
        &first.handler,
        state.shared.pass_through_handler.get().unwrap()
    ));
    assert!(Arc::ptr_eq(&first.vertex_tokens, &second.vertex_tokens));
    assert!(Arc::ptr_eq(&first.vertex_tokens, &process.vertex_tokens));
    assert!(Arc::ptr_eq(&first.routes, &second.routes));
    assert!(Arc::ptr_eq(&first.dispatch.routes, &process.routes));
    assert!(Arc::ptr_eq(
        &first.credentials.router,
        &second.credentials.router
    ));
    assert!(Arc::ptr_eq(
        &first.ports.credentials.router,
        &process.credentials
    ));
}
