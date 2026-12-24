use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::realtime_contracts::close::CloseFrame;
use betterlite_core::api::request_principal_metadata::Metadata;
use betterlite_core::api::request_setup_options::{
    CallbackVarsDecryption, RequestSetupOptions, RequestSetupSettings,
};
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamLoggingQueue;
use betterlite_logging::reservation_binding::ReservationBinder;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use bytes::Bytes;
use chrono::Utc;
use http::HeaderMap;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use thiserror::Error;
use url::Url;
use uuid::Uuid;

use self::call::{CallStart, RelayCall, RelayView};
use self::finish::final_close;
use self::session::{Session, VERTEX_LIVE_MARKER};
use crate::config_overlay_port::runtime_overrides::url_policy::LiveProviderHosts;
use crate::pass_through_lifecycle::request_prep::errors::PassThroughError;
use crate::pass_through_lifecycle::request_prep::logging::LoggingObjectFactory;
use crate::pass_through_lifecycle::request_prep::types::{PreCallInput, ProxyHooks};
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_server_guardrails::failure_hook::lift::PASS_THROUGH_CALL_TYPE;
use betterlite_server_passthrough::pass_through_logging::success_completion::completion::PassThroughSuccessCompletion;
use betterlite_server_passthrough::passthrough::websocket::WebSocketState;
use betterlite_server_passthrough::passthrough_openai_routes::socket::SocketError as RouteSocketError;

mod call;
mod call_log;
mod failure;
mod finish;
mod loops;
mod session;
mod setup;
mod success;
mod tests;

// Starlette's websocket.receive message: text, bytes, a disconnect, or a message with neither field
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientFrame {
    Text(String),
    Binary(Bytes),
    Disconnect,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct SocketError {
    pub message: String,
}

// B3628's routes see the same socket failure through their own error type
impl From<SocketError> for RouteSocketError {
    fn from(error: SocketError) -> Self {
        Self {
            message: error.message,
        }
    }
}

#[async_trait]
pub trait ClientSocket: Send + Sync {
    async fn accept(&self) -> Result<(), SocketError>;
    async fn receive(&self) -> Result<ClientFrame, SocketError>;
    async fn send_text(&self, text: &str) -> Result<(), SocketError>;
    async fn send_bytes(&self, bytes: Bytes) -> Result<(), SocketError>;
    async fn close(&self, code: u16, reason: &str) -> Result<(), SocketError>;
    fn headers(&self) -> HeaderMap;
    fn client_state(&self) -> WebSocketState;
    fn application_state(&self) -> WebSocketState;
}

// websockets' InvalidStatus is the only failure the relay treats as a refusal; everything else is unexpected
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ConnectError {
    #[error("the upstream refused the WebSocket upgrade with HTTP {status}")]
    Rejected { status: u16 },
    #[error("{0}")]
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpstreamEvent {
    Text(String),
    Binary(Bytes),
    Closed(Option<CloseFrame>),
}

#[async_trait]
pub trait UpstreamConnector: Send + Sync {
    async fn connect(
        &self,
        target: &Url,
        headers: &IndexMap<String, String>,
    ) -> Result<Box<dyn UpstreamSocket>, ConnectError>;
}

#[async_trait]
pub trait UpstreamSocket: Send + Sync {
    async fn send_text(&self, text: &str) -> Result<(), SocketError>;
    async fn send_bytes(&self, bytes: Bytes) -> Result<(), SocketError>;
    async fn recv(&self) -> Result<UpstreamEvent, SocketError>;
    async fn close(&self) -> Result<(), SocketError>;
}

// the caller's Vertex Live model rewrite, which the relay and the view hold across their await points
pub type SetupModelRewriter = dyn Fn(&str) -> String + Send + Sync;

// websocket_passthrough_request's arguments: the target, its headers, the labels and the Vertex Live rewrite
pub struct WebSocketArgs {
    pub target: String,
    pub custom_headers: IndexMap<String, String>,
    pub forward_headers: bool,
    pub endpoint: Option<String>,
    pub cost_per_request: Option<Decimal>,
    pub accept_websocket: bool,
    pub setup_model_rewriter: Option<Arc<SetupModelRewriter>>,
}

pub struct WebSocketDeps {
    pub hooks: Arc<dyn ProxyHooks>,
    pub logs: Arc<dyn LoggingObjectFactory>,
    pub worker: Arc<dyn StreamLoggingQueue>,
    pub completion: Arc<PassThroughSuccessCompletion>,
    pub binder: Arc<dyn ReservationBinder>,
    pub connector: Arc<dyn UpstreamConnector>,
    pub redactor: Arc<Redactor>,
    pub destinations: LiveProviderHosts,
}

// the three errors LiteLLM lets escape; every other problem is handled inside the relay
#[derive(Debug, Error)]
pub enum WebSocketRelayError {
    #[error("the WebSocket connection could not be accepted: {0}")]
    Accept(String),
    #[error("the pass-through pre-call hook failed")]
    PreCallHook(#[source] PassThroughError),
    #[error("the pass-through failure hook failed")]
    FailureHook(#[source] PassThroughError),
}

pub struct WebSocketRelay {
    deps: WebSocketDeps,
    callbacks: RwLock<RequestSetupOptions<(), PlaintextDecryption, BTreeMap<String, String>>>,
}

impl WebSocketRelay {
    #[must_use]
    pub const fn new(deps: WebSocketDeps) -> Self {
        let callbacks = RequestSetupOptions {
            settings: RequestSetupSettings {
                callback_disabling: false,
                missing_session_id: None,
                otel_v2_enabled: false,
                default_team_settings: Vec::new(),
                allowed_hosts: Vec::new(),
            },
            session_ids: (),
            decryption: PlaintextDecryption,
            environment: BTreeMap::<String, String>::new(),
        };
        Self {
            deps,
            callbacks: RwLock::new(callbacks),
        }
    }

    pub async fn relay(
        &self,
        args: &WebSocketArgs,
        client: &dyn ClientSocket,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), WebSocketRelayError> {
        let start = CallStart {
            start_time: Utc::now().fixed_offset(),
            call_id: Uuid::new_v4().to_string(),
        };
        let endpoint = args.endpoint.as_deref().unwrap_or("None");
        tracing::info!(
            "WebSocket passthrough ({endpoint}): Starting WebSocket connection to {}",
            args.target
        );
        if args.accept_websocket {
            if let Err(error) = client.accept().await {
                return Err(WebSocketRelayError::Accept(error.to_string()));
            }
            tracing::debug!("WebSocket passthrough ({endpoint}): WebSocket connection accepted");
        }
        let call = RelayCall { args, client, auth };
        let session = match setup::setup(self, &call, &start) {
            Ok(session) => session,
            Err(failure) => {
                return failure::report_failure(self, &call, failure, None, endpoint).await;
            }
        };
        let body = JsonMap::new();
        let pre_call = PreCallInput {
            auth,
            body: &body,
            logging_obj: &session.logging,
            call_type: PASS_THROUGH_CALL_TYPE,
            endpoint_type: EndpointType::Generic,
        };
        if let Err(error) = self.deps.hooks.pre_call_hook(pre_call) {
            return Err(WebSocketRelayError::PreCallHook(error));
        }
        self.run_session(&call, session).await
    }

    async fn run_session(
        &self,
        call: &RelayCall<'_>,
        session: Session,
    ) -> Result<(), WebSocketRelayError> {
        let endpoint = call.args.endpoint.as_deref().unwrap_or("None");
        let view = RelayView {
            endpoint,
            vertex_endpoint: call
                .args
                .endpoint
                .as_deref()
                .filter(|value| value.contains(VERTEX_LIVE_MARKER)),
            rewriter: call.args.setup_model_rewriter.as_deref(),
        };
        let guarded = Mutex::new(session);
        match finish::run(self, call, &guarded, &view).await {
            Ok(()) => {
                final_close(call.client).await;
                Ok(())
            }
            Err(failure) => {
                failure::report_failure(self, call, failure, Some(&guarded), endpoint).await
            }
        }
    }
}

struct PlaintextDecryption;

impl CallbackVarsDecryption for PlaintextDecryption {
    fn decrypt(&self, metadata: &Metadata) -> Metadata {
        metadata.clone()
    }
}
