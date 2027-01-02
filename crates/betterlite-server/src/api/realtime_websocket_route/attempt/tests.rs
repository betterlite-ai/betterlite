#![cfg(test)]

use super::{Provider, RealtimeAttempt, RelayError, classify, parameters};
use crate::api::realtime_secret_routes::call::logging_state;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_calls::websocket_executors::WebsocketAttempt as _;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::realtime_backend_transport::error::ClientCloseError;
use betterlite_core::api::realtime_backend_transport::protocol::{
    ClientHandle, RealtimeClientSocket,
};
use betterlite_core::api::realtime_connect::RealtimeConnectError;
use betterlite_core::api::realtime_contracts::error::{RealtimeContractError, WebSocketError};
use betterlite_core::api::realtime_contracts::transport::WebSocketScope;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_provider::api::realtime_websocket_session::error::RealtimeSessionError;
use betterlite_router::fallback_attempts::targets::apply_target;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{class_status, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::GenericRequest;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::OnceCell;
use tokio::{task::yield_now, time::timeout};

#[tokio::test]
async fn handoff_unknown_key() {
    missing(RealtimeAttempt::NAME).await;
}

#[test]
fn classify_resolution() {
    let source = ResolutionError::MissingProvider {
        model: "unknown".to_owned(),
    };
    let error = RelayError::Connect(RealtimeConnectError::Resolution(source));
    assert!(matches!(
        classify(&error, &OnceCell::new()),
        ErrorClass::BadRequest(_)
    ));
}

#[rstest]
#[case::credentials(Some(401))]
#[case::committed(Some(400))]
#[case::runtime(None)]
fn classify_bedrock(#[case] status: Option<u16>) {
    let error = RelayError::Session(RealtimeSessionError::Bedrock {
        status,
        source: Box::new(io::Error::other("bedrock")),
    });
    let gone = OnceCell::new();
    assert_eq!(class_status(&classify(&error, &gone)), status);
    assert!(gone.get().is_none());
}

#[rstest]
#[case::close(RealtimeSessionError::Close(ClientCloseError::Other {message:"gone".to_owned()}))]
#[case::runtime(RealtimeSessionError::UnexpectedClose {close_error:ClientCloseError::Runtime {message:"gone".to_owned()}})]
#[case::contract(RealtimeSessionError::Contract(RealtimeContractError::Socket(WebSocketError {message:"gone".to_owned()})))]
fn client_gone_keeps_error(#[case] error: RealtimeSessionError) {
    let gone = OnceCell::new();
    let class = classify(&RelayError::Session(error), &gone);
    assert_eq!(class_status(&class), None);
    assert_eq!(gone.get(), Some(&class));
}

pub(crate) async fn missing(name: &str) {
    let calls = router_calls(&state_for(&empty_config())).unwrap();
    let executor = calls.call_types.executors.executor(name).unwrap();
    let request = GenericRequest {
        call_type: name.to_owned(),
        args: RequestMap::from([("websocket".to_owned(), Json::Text("unknown".to_owned()))]),
        caller: None,
        logging: None,
    };
    let Err(error) = executor.call(request).await else {
        panic!("expected an error")
    };
    assert_eq!(error.to_string(), "missing upload for the requested file");
}

struct Silent;

#[async_trait]
impl RealtimeClientSocket for Silent {
    async fn send_text(&mut self, _data: &str) -> Result<(), WebSocketError> {
        panic!("unexpected write")
    }
    async fn receive_text(&mut self) -> Result<String, WebSocketError> {
        panic!("unexpected read")
    }
    async fn close(&mut self, _code: u16, _reason: Option<&str>) -> Result<(), ClientCloseError> {
        panic!("unexpected close")
    }
}

pub(crate) fn test_log(server: &ServerState, name: &str) -> LoggingHandle {
    let initial = logging_state(server, "primary", name, &RequestMap::new()).unwrap();
    LoggingHandle {
        state: Arc::new(Mutex::new(initial)),
        correlation: Arc::default(),
        deferred: Arc::default(),
    }
}

fn session(server: Arc<ServerState>) -> RealtimeAttempt {
    let provider = Provider::build(&server).unwrap();
    RealtimeAttempt {
        server,
        provider: Arc::new(provider),
        key: UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap(),
        client: ClientHandle {
            socket: Arc::new(AsyncMutex::new(Box::new(Silent))),
            scope: WebSocketScope::default(),
        },
        query: IndexMap::new(),
        client_sent_beta: false,
        bedrock_scope: Arc::default(),
        gone: OnceCell::new(),
    }
}

#[tokio::test]
async fn state_back_after_raise() {
    let server = state_for(&empty_config());
    let calls = router_calls(&server).unwrap();
    let name = RealtimeAttempt::NAME;
    let handle = test_log(&server, name);
    let id = handle.state.lock().unwrap().litellm_call_id.clone();
    let guard = calls.websockets.realtime.insert("test", session(server));
    let model = Json::Text("anthropic/claude-3-haiku-20240307".to_owned());
    let key = Json::Text(guard.key.clone());
    let args = RequestMap::from([("websocket".to_owned(), key), ("model".to_owned(), model)]);
    let executor = calls.call_types.executors.executor(name).unwrap();
    let request = || GenericRequest {
        call_type: name.to_owned(),
        args: args.clone(),
        caller: None,
        logging: Some(handle.clone()),
    };
    let Err(error) = executor.call(request()).await else {
        panic!("expected an error")
    };
    assert_eq!(
        error.to_string(),
        "Unsupported model: claude-3-haiku-20240307"
    );
    let entry = calls.websockets.realtime.get(&guard.key).unwrap();
    let class = plain_error("gone");
    entry.gone.set(class.clone()).unwrap();
    let Err(retry) = executor.call(request()).await else {
        panic!("expected a closed client")
    };
    assert_eq!(retry.class(), class);
    let returned = handle.state.lock().unwrap();
    assert_eq!(returned.litellm_call_id, id);
    assert_eq!(
        returned.model_call_details.get("has_logged_async_failure"),
        Some(&Json::Bool(true))
    );
}

#[tokio::test]
async fn vertex_fallback_overrides_startup_row() {
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }
        .load("model_list:\n  - model_name: backup\n    litellm_params: {model: vertex_ai/gemini, vertex_project: old, vertex_location: us-east1}").unwrap();
    let state = state_for(&config);
    let mut row = state.executor.deployments.first().unwrap().clone();
    row.vertex_project = Some("old".to_owned());
    row.vertex_location = Some("us-east1".to_owned());
    row.vertex_credentials = Some(SecretString::from("cached"));
    let target = serde_json::from_str(r#"{"model":"backup","vertex_project":"fallback","vertex_location":"us-west1","vertex_credentials":"fresh","api_key":"override"}"#).unwrap();
    let mut args = RequestMap::from([("model".to_owned(), Json::Text("primary".to_owned()))]);
    apply_target(&mut args, &target).unwrap();
    let params = parameters(&args, &row).unwrap();
    assert_eq!(params.vertex_project.as_deref(), Some("fallback"));
    assert_eq!(params.vertex_location.as_deref(), Some("us-west1"));
    assert_eq!(
        params.vertex_credentials,
        Some(Json::Text("fresh".to_owned()))
    );
    assert_eq!(params.api_key.unwrap().expose_secret(), "override");
    let defaults = parameters(&RequestMap::new(), &row).unwrap();
    assert_eq!(defaults.vertex_project, row.vertex_project);
    assert_eq!(defaults.vertex_location, row.vertex_location);
    assert_eq!(
        defaults.vertex_credentials,
        Some(Json::Text("cached".to_owned()))
    );
}

// the merged row's realtime_protocol, api_version and azure_ad_token reach the connect params, so an Azure row on beta dials beta with no client beta header
#[test]
fn row_transport_reaches_the_connect_params() {
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }
        .load("model_list:\n  - model_name: voice\n    litellm_params: {model: openai/gpt-realtime, api_key: sk-voice}\n")
        .unwrap();
    let state = state_for(&config);
    let row = state.executor.deployments.first().unwrap().clone();
    let args: RequestMap = serde_json::from_str(
        r#"{"api_base":"https://azure.example","api_version":"2024-10-01-preview","realtime_protocol":"beta","timeout":9,"azure_ad_token":"ad-token"}"#,
    )
    .unwrap();
    let params = parameters(&args, &row).unwrap();
    assert_eq!(params.realtime_protocol.as_deref(), Some("beta"));
    assert_eq!(params.api_version.as_deref(), Some("2024-10-01-preview"));
    assert_eq!(params.api_base.as_deref(), Some("https://azure.example"));
    assert_eq!(params.timeout, Some(9.0_f64));
    let token = params.azure_ad_token.as_ref().unwrap();
    assert_eq!(token.expose_secret(), "ad-token");
}

// A close frame can be sent while the router is still deciding whether to retry.
pub(crate) async fn completed(server: &ServerState, model: &str, attempts: u64) {
    let calls = server.shared.router_calls.get().unwrap();
    let entries = &calls.websockets;
    timeout(Duration::from_secs(10), async {
        while !entries.realtime.files.lock().unwrap().is_empty()
            || !entries.responses.files.lock().unwrap().is_empty()
        {
            yield_now().await;
        }
    })
    .await
    .unwrap();
    let counts = calls.completion.counters.lock().unwrap();
    assert_eq!(counts.get(model).unwrap().total, attempts);
    assert_eq!(counts.values().map(|count| count.success).sum::<u64>(), 1);
    assert_eq!(
        counts.values().map(|count| count.total).sum::<u64>(),
        attempts
    );
}
