use std::sync::Arc;
use std::time::Duration;

use super::attempt::ResponsesAttempt;
use super::managed;
use async_trait::async_trait;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket};
use betterlite_azure::responses::url::websocket_url;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::api_boundaries::ApiLimits;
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
use betterlite_core::api::responses_ws_native::request::{routed_first_frame, ws_request_defaults};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_http::tls::{TlsError, websocket_client_config};
use betterlite_http::websocket_client::connect;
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
use http::{HeaderValue, header};
use secrecy::ExposeSecret as _;
use tokio::{sync::Mutex, time::timeout};
use url::Url;

use super::relay::{Backend, NoGuard};
use super::{Call, INTERNAL, Socket, SocketError};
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
    #[error(transparent)]
    Relay(#[from] Failure),
}

pub(super) async fn dispatch(
    attempt: &ResponsesAttempt,
    deployment: &ChatDeployment,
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
    let url = target_url(deployment, &name, provider)?;
    let result = match open(state, deployment, url, &attempt.limits).await {
        Ok(mut backend) => relay(&mut backend, provider, &name, state, call)
            .await
            .map_err(SessionError::Relay),
        Err(error) => Err(error),
    };
    match result {
        Ok(returned) => return Ok(returned),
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
    url: Url,
    limits: &ApiLimits,
) -> Result<Backend, SessionError> {
    // The realtime SSL context reads only the global ssl_verify.
    let policy = TlsPolicy::resolve(&state.config, &state.shared.environment, None)
        .map_err(TlsError::from)?;
    let tls = websocket_client_config(&policy.verification)?;
    let mut headers = Vec::new();
    if let Some(secret) = deployment.credential() {
        let mut value = HeaderValue::from_str(secret.expose_secret())
            .map_err(|_invalid| WebSocketClientError::Protocol)?;
        value.set_sensitive(true);
        headers.push((header::AUTHORIZATION, value));
    }
    let connection = connect(WebSocketRequest {
        url,
        headers: &headers,
        tls: Some(Arc::new(tls)),
        max_message_size: limits.max_json_bytes,
        open_timeout: deployment.timeout,
        keepalive: None,
        proxy: None,
    })
    .await?;
    Ok(Backend::from(connection))
}

async fn relay(
    backend: &mut Backend,
    provider: &'static str,
    name: &str,
    state: &ServerState,
    call: &Call,
) -> Result<Option<Failure>, Failure> {
    let raw = JsonValue::Object(call.data.clone());
    let mut fields: JsonObject = serde_json::from_value(raw).map_err(|error| Failure {
        status: Status::Integer(500),
        message: error.to_string(),
    })?;
    let text = call
        .data
        .get("first_message")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let first = routed_first_frame(text, fields.get("input"));
    backend.first = Some(first.clone());
    fields.shift_remove("input");
    fields.shift_remove("previous_response_id");
    let defaults = request_defaults(&fields)?;
    let client = Frontend(call.socket.as_ref(), WebSocketScope::default());
    let relay = ResponsesWsRelay::<NoGuard, _, _>::new(RelaySetup {
        websocket: &client,
        backend,
        logging: None,
        user_api_key_dict: Some(&call.key),
        request_data: Some(fields),
        first_message: Some(first),
        guardrail_callbacks: None,
        output_guardrail_callbacks: None,
        quota_callbacks: None,
        authorized_model: Some(name),
        custom_llm_provider: Some(provider),
        request_defaults: defaults.as_ref(),
        redactor: &state.executor.redactor,
    });
    Ok(relay.bidirectional_forward().await.map(|error| Failure {
        status: Status::Integer(i64::from(error.metadata().status_code)),
        message: class_message(&error),
    }))
}

// Proxy metadata is for the relay, never a provider request default.
pub(super) fn request_defaults(
    fields: &JsonObject,
) -> Result<Option<WsRequestDefaults<Json>>, Failure> {
    let mut params = fields.clone();
    params.shift_remove("metadata");
    let defaults = ws_request_defaults(&params, false).map_err(|error| Failure {
        status: Status::Integer(500),
        message: error.to_string(),
    })?;
    let empty = defaults.fill_missing.is_empty() && defaults.overrides.is_empty();
    Ok((!empty).then_some(defaults))
}
