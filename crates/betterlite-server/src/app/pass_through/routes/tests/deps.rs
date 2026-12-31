mod failures;
mod held_socket;
mod lifetimes;
mod settings;
mod shared;
mod targets;
mod writes;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::http::Extensions;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_config::loader::ConfigLoader;
use betterlite_logging::logging_state::types::DynamicCallbacks;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_base::middleware::budget_release::ReservationReleaser;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use chrono::DateTime;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::app::pass_through::routes::deps::logging::PassThroughLogs;
use crate::app::pass_through::routes::deps::pool::SharedClientPool;
use crate::pass_through_lifecycle::request_prep::logging::{
    LoggingObjectFactory as _, LoggingObjectSpec, PassThroughLoggingObject,
};
use crate::pass_through_lifecycle::request_prep::prepare::PassThroughClientPool as _;
use crate::passthrough::callbacks::{TRUSTED_CALLBACK_VARS_FIELD, TeamCallbackWiring};
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

const PUBLIC_KEY: &str = "pk-team";

#[derive(Default)]
struct Releases(AtomicUsize);

#[async_trait]
impl ReservationReleaser for Releases {
    type Reservation = ReservationHandle;
    type Error = SettlementError;

    async fn release(&self, _reservation: &ReservationHandle) -> Result<(), SettlementError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn reserve(extensions: &Extensions) {
    let slot = extensions
        .get::<ReservationSlot<ReservationHandle>>()
        .unwrap();
    slot.set(ReservationHandle::new(
        Decimal::ONE,
        Vec::new(),
        Decimal::ZERO,
    ));
}

async fn listen(app: Router, serving: &mut JoinSet<()>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    serving.spawn(async move { axum::serve(listener, app).await.unwrap() });
    address
}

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
