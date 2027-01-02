use std::sync::Arc;
use std::time::Duration;

use super::attempt::plan::{Plan, prepare};
use super::attempt::{ResponsesAttempt, logging::Native};
use super::managed;
use async_trait::async_trait;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket};
use betterlite_azure::responses::url::websocket_url;
use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::realtime_contracts::{
    close::{close_after_handshake_refusal, websocket_close_reason},
    error::WebSocketError,
    transport::{ClientWebSocket, ScopedWebSocket, WebSocketScope},
};
use betterlite_core::api::responses_provider_selection::prefixes::strip_responses_routing_prefix;
use betterlite_core::api::responses_ws_auth::{Failure, Status};
use betterlite_core::api::responses_ws_native::relay::{
    RelaySetup, ResponsesWsRelay, forward::ForwardRelay as _,
};
use betterlite_core::api::responses_ws_native::request::ws_request_defaults;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_http::tls::{TlsError, websocket_client_config};
use betterlite_http::websocket_client::connect;
use betterlite_http::websocket_client::connection::WebSocketConnection;
use betterlite_http::websocket_client::error::WebSocketClientError;
use betterlite_http::websocket_client::request::WebSocketRequest;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_shapes::websocket::{
    ResponsesClientWebSocket, WsRequestDefaults,
};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_sdk::call_wrapper::error::plain_error;
use futures_util::{
    SinkExt as _, StreamExt as _,
    stream::{SplitSink, SplitStream},
};
use tokio::{sync::Mutex, time::timeout};
use url::Url;

use super::attempt::callbacks::collect;
use super::relay::Backend;
use super::{Call, INTERNAL, Socket, SocketError};
use crate::proxy_logging::state::callbacks::callbacks;
use crate::state::ServerState;

const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Client {
    input: Mutex<SplitStream<WebSocket>>,
    output: Mutex<SplitSink<WebSocket, Message>>,
}

impl From<WebSocket> for Client {
    fn from(socket: WebSocket) -> Self {
        let (output, input) = socket.split();
        Self {
            input: Mutex::new(input),
            output: Mutex::new(output),
        }
    }
}

#[async_trait]
impl Socket for Client {
    async fn receive(&self) -> Result<String, SocketError> {
        loop {
            match self.input.lock().await.next().await.transpose()? {
                Some(Message::Text(text)) => return Ok(text.to_string()),
                Some(Message::Binary(_)) => return Err(SocketError::Binary),
                Some(Message::Ping(_) | Message::Pong(_)) => {}
                Some(Message::Close(_)) | None => return Err(SocketError::Disconnected),
            }
        }
    }

    async fn send(&self, text: &str) -> Result<(), SocketError> {
        let message = Message::Text(Utf8Bytes::from(text));
        let mut writer = self.output.lock().await;
        timeout(WRITE_TIMEOUT, writer.send(message))
            .await
            .map_err(|_elapsed| SocketError::Timeout)??;
        Ok(())
    }

    async fn close(&self, code: u16, reason: &str) {
        let message = Message::Close(Some(CloseFrame {
            code,
            reason: Utf8Bytes::from(reason),
        }));
        let mut writer = self.output.lock().await;
        let _sent = timeout(WRITE_TIMEOUT, writer.send(message)).await;
    }
}

struct Frontend<'session>(&'session dyn Socket, WebSocketScope);

impl ScopedWebSocket for Frontend<'_> {
    fn scope(&self) -> &WebSocketScope {
        &self.1
    }
}

#[async_trait]
impl ClientWebSocket for Frontend<'_> {
    async fn send_text(&mut self, data: &str) -> Result<(), WebSocketError> {
        self.0.send(data).await.map_err(|error| WebSocketError {
            message: error.to_string(),
        })
    }

    async fn receive_text(&mut self) -> Result<String, WebSocketError> {
        self.0.receive().await.map_err(|error| WebSocketError {
            message: error.to_string(),
        })
    }

    async fn close(&mut self, code: u16, reason: Option<&str>) -> Result<(), WebSocketError> {
        self.0.close(code, reason.unwrap_or_default()).await;
        Ok(())
    }
}

impl ResponsesClientWebSocket for Frontend<'_> {
    type Error = SocketError;
    async fn send_text<'call>(&'call self, data: &'call str) -> Result<(), Self::Error> {
        self.0.send(data).await
    }
    async fn receive_text(&self) -> Result<String, Self::Error> {
        self.0.receive().await
    }
}

#[derive(Debug, thiserror::Error)]
enum SessionError {
    #[error(transparent)]
    Tls(#[from] TlsError),
    #[error(transparent)]
    Dial(#[from] WebSocketClientError),
}

pub(super) async fn dispatch(
    attempt: &ResponsesAttempt,
    deployment: &ChatDeployment,
    args: &JsonObject,
) -> Result<Option<Failure>, ErrorClass> {
    let state = &attempt.server;
    let call = &attempt.call;
    let (provider, name) = match &deployment.provider {
        Provider::OpenAi { model: upstream } => {
            ("openai", strip_responses_routing_prefix(upstream))
        }
        Provider::Unsupported { model: other } => {
            if let Some(azure) = other.strip_prefix("azure/") {
                ("azure", azure.to_owned())
            } else {
                managed::serve(call, deployment, &attempt.router, state).await;
                return Ok(None);
            }
        }
    };
    let plan = prepare(state, deployment, args, provider, name).await?;
    let logging = Native::start(attempt, &plan, args)?;
    match open(state, deployment, &plan, &logging).await {
        Ok(connection) => {
            let returned = relay(connection, &plan, state, call, &logging).await;
            logging.finish().await;
            return Ok(returned);
        }
        Err(SessionError::Dial(WebSocketClientError::Status { status })) => {
            let mut socket = Frontend(call.socket.as_ref(), WebSocketScope::default());
            let _closed = close_after_handshake_refusal(&mut socket, status).await;
        }
        Err(error) => {
            let redactor = &state.executor.redactor;
            let reason = redactor.redact_string(&format!("{INTERNAL}: {error}"));
            let bounded = websocket_close_reason(&reason, INTERNAL);
            call.socket.close(1011, &bounded).await;
        }
    }
    Ok(None)
}

pub(super) fn target_url(
    deployment: &ChatDeployment,
    model: &str,
    provider: &str,
) -> Result<Url, ErrorClass> {
    if provider == "azure" {
        let target = websocket_url(
            (!deployment.api_base.is_empty()).then_some(deployment.api_base.as_str()),
        )
        .map_err(|error| plain_error(&error.to_string()))?;
        Url::parse(&target).map_err(|error| plain_error(&error.to_string()))
    } else {
        let mut target = deployment
            .endpoint_for("responses")
            .map_err(|error| plain_error(&error.to_string()))?;
        let secure = target.scheme() == "https";
        target
            .set_scheme(if secure { "wss" } else { "ws" })
            .map_err(|()| plain_error(&WebSocketClientError::Url.to_string()))?;
        if !target.query_pairs().any(|(key, _value)| key == "model") {
            target.query_pairs_mut().append_pair("model", model);
        }
        Ok(target)
    }
}

async fn open(
    state: &ServerState,
    deployment: &ChatDeployment,
    plan: &Plan,
    logging: &Native<'_>,
) -> Result<WebSocketConnection, SessionError> {
    // LiteLLM's realtime SSL context reads only the global ssl_verify, never a deployment's
    let tls = TlsPolicy::resolve(&state.config, &state.shared.environment, None)
        .map_err(TlsError::from)
        .and_then(|policy| websocket_client_config(&policy.verification))?;
    logging.connecting();
    let connection = connect(WebSocketRequest {
        url: plan.url.clone(),
        headers: &plan.headers,
        tls: Some(Arc::new(tls)),
        max_message_size: state.config.sections.openai_realtime.max_message_size_bytes,
        open_timeout: deployment.timeout,
        keepalive: None,
        proxy: None,
    })
    .await?;
    Ok(connection)
}

async fn relay(
    connection: WebSocketConnection,
    plan: &Plan,
    state: &ServerState,
    call: &Call,
    logging: &Native<'_>,
) -> Option<Failure> {
    let mut backend = Backend::from(connection);
    backend.first = Some(plan.first.clone());
    let client = Frontend(call.socket.as_ref(), WebSocketScope::default());
    let listed = callbacks(&state.shared.proxy_logging).await;
    let policies = collect(state, &listed, &backend.pending).await;
    let relay = ResponsesWsRelay::new(RelaySetup {
        websocket: &client,
        backend: &backend,
        logging: Some(logging),
        user_api_key_dict: Some(&call.key),
        request_data: Some(plan.data.clone()),
        first_message: Some(plan.first.clone()),
        guardrail_callbacks: Some(&policies.input),
        output_guardrail_callbacks: Some(&policies.output),
        quota_callbacks: Some(&policies.quota),
        authorized_model: Some(&plan.name),
        custom_llm_provider: Some(plan.provider),
        request_defaults: plan.defaults.as_ref(),
        redactor: &state.executor.redactor,
    });
    let _bound = backend.shared.set(&relay.request_data);
    relay.bidirectional_forward().await.map(|error| Failure {
        status: Status::Integer(i64::from(error.metadata().status_code)),
        message: class_message(&error),
    })
}

// Proxy metadata is for the relay, never a provider request default.
pub(super) fn request_defaults(
    fields: &JsonObject,
    auto_summary: bool,
) -> Result<Option<WsRequestDefaults<Json>>, ErrorClass> {
    let mut params = fields.clone();
    params.shift_remove("metadata");
    params.shift_remove("input");
    params.shift_remove("previous_response_id");
    let defaults = ws_request_defaults(&params, auto_summary)
        .map_err(|error| plain_error(&error.to_string()))?;
    let empty = defaults.fill_missing.is_empty() && defaults.overrides.is_empty();
    Ok((!empty).then_some(defaults))
}
