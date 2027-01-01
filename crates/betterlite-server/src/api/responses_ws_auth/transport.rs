use std::sync::Arc;
use std::time::Duration;

use super::managed;
use async_trait::async_trait;
use axum::Router;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket};
use betterlite_azure::responses::url::websocket_url;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_provider_selection::prefixes::strip_responses_routing_prefix;
use betterlite_core::api::responses_ws_auth::{Failure, Status};
use betterlite_core::api::responses_ws_native::relay::{
    RelaySetup, ResponsesWsRelay, forward::ForwardRelay as _,
};
use betterlite_core::api::responses_ws_native::request::{routed_first_frame, ws_request_defaults};
use betterlite_error::error::class_message;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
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
use betterlite_sdk::call_setup::RequestMap;
use futures_util::{
    SinkExt as _, StreamExt as _,
    stream::{SplitSink, SplitStream},
};
use http::{HeaderValue, header};
use rustls::ClientConfig;
use secrecy::ExposeSecret as _;
use tokio::{sync::Mutex, time::timeout};
use url::Url;

use super::relay::{Backend, NoGuard};
use super::{Call, Socket, SocketError};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::realtime::request_calls;
use crate::app::inference::router_routing::selection::{routed_row, row_deployment};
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

    async fn close(&self, code: u16, reason: &'static str) {
        let message = Message::Close(Some(CloseFrame {
            code,
            reason: Utf8Bytes::from(reason),
        }));
        let mut writer = self.output.lock().await;
        let _sent = timeout(WRITE_TIMEOUT, writer.send(message)).await;
    }
}

struct Frontend<'session>(&'session dyn Socket);

impl ResponsesClientWebSocket for Frontend<'_> {
    type Error = SocketError;
    async fn send_text<'call>(&'call self, data: &'call str) -> Result<(), Self::Error> {
        self.0.send(data).await
    }
    async fn receive_text(&self) -> Result<String, Self::Error> {
        self.0.receive().await
    }
}

pub(super) async fn dispatch(
    state: &Arc<ServerState>,
    limits: &ApiLimits,
    call: &Call<'_>,
    router: &Router,
) -> Result<Option<Failure>, Failure> {
    let deployment = selected(state, call).await?;
    let (provider, name) = match &deployment.provider {
        Provider::OpenAi { model: upstream } => {
            ("openai", strip_responses_routing_prefix(upstream))
        }
        Provider::Unsupported { model: other } => {
            if let Some(azure) = other.strip_prefix("azure/") {
                ("azure", azure.to_owned())
            } else {
                managed::serve(call, &deployment, router, state).await;
                return Ok(None);
            }
        }
    };
    // LiteLLM's realtime SSL context reads only the global ssl_verify, never a deployment's
    let tls = TlsPolicy::resolve(&state.config, &state.shared.environment, None)
        .map_err(TlsError::from)
        .and_then(|policy| websocket_client_config(&policy.verification))
        .map_err(|error| Failure {
            status: Status::Integer(500),
            message: error.to_string(),
        })?;
    let mut backend = open(&deployment, &name, provider, limits, Arc::new(tls))
        .await
        .map_err(|error| connect_failure(&error))?;
    relay(&mut backend, provider, &name, state, call).await
}

// _aresponses_websocket's deployment: the router's pick over the request kwargs, resolved as its own attempt would be
async fn selected(state: &Arc<ServerState>, call: &Call<'_>) -> Result<ChatDeployment, Failure> {
    let internal = |message: String| Failure {
        status: Status::Integer(500),
        message,
    };
    let model = call
        .data
        .get("model")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let calls = request_calls(state)
        .await
        .map_err(|error| internal(error.to_string()))?;
    let request: RequestMap =
        converted(&call.data).map_err(|class| internal(class_message(&class)))?;
    let row = routed_row(state, &calls, model, &request, Some(call.key))
        .await
        .map_err(|_unrouted| {
            let route = <&str>::from(call.route_type);
            let endpoint = route_endpoint(route).unwrap_or(route);
            let error = ProxyModelNotFoundError::new(endpoint, model, true);
            Failure {
                status: Status::Integer(400),
                message: format!("400: {{'error': '{error}'}}"),
            }
        })?;
    row_deployment(&calls, &row.litellm_params, &row.model_info)
        .map_err(|error| internal(error.to_string()))
}

fn connect_failure(error: &WebSocketClientError) -> Failure {
    let code = if let WebSocketClientError::Status { status } = error {
        i64::from(*status)
    } else {
        500
    };
    Failure {
        status: Status::Integer(code),
        message: error.to_string(),
    }
}

pub(super) fn target_url(
    deployment: &ChatDeployment,
    model: &str,
    provider: &str,
) -> Result<Url, WebSocketClientError> {
    if provider == "azure" {
        let target = websocket_url(Some(&deployment.api_base))
            .map_err(|_invalid| WebSocketClientError::Url)?;
        Url::parse(&target).map_err(|_invalid| WebSocketClientError::Url)
    } else {
        let mut target = deployment
            .endpoint_for("responses")
            .map_err(|_invalid| WebSocketClientError::Url)?;
        let secure = target.scheme() == "https";
        target
            .set_scheme(if secure { "wss" } else { "ws" })
            .map_err(|()| WebSocketClientError::Url)?;
        if !target.query_pairs().any(|(key, _value)| key == "model") {
            target.query_pairs_mut().append_pair("model", model);
        }
        Ok(target)
    }
}

async fn open(
    deployment: &ChatDeployment,
    model: &str,
    provider: &str,
    limits: &ApiLimits,
    tls: Arc<ClientConfig>,
) -> Result<Backend, WebSocketClientError> {
    let url = target_url(deployment, model, provider)?;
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
        tls: Some(tls),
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
    call: &Call<'_>,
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
    let client = Frontend(call.socket);
    let relay = ResponsesWsRelay::<NoGuard, _, _>::new(RelaySetup {
        websocket: &client,
        backend,
        logging: None,
        user_api_key_dict: Some(call.key),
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
