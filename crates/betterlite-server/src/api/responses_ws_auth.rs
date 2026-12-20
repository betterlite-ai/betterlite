use crate::auth::auth_identity::AuthContext;
use crate::auth::entity_model_access::EntityModelRule;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::{ApiBoundariesInput, ApiLimits, JsonBoundary};
use betterlite_core::api::responses_ws_auth::{ErrorFrame, Failure, FirstError, FirstFrame};
use betterlite_openai::openai_base_config::Object;
use bytes::Bytes;
use http::{Request, request::Parts};
use tokio::time::timeout;

use self::admission::{Access, AdmissionError, scope_path};
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::PreCall;

mod admission;
pub(crate) mod live;
mod managed;
mod relay;
mod tests;
mod transport;

pub(crate) const PATH: &str = "/v1/responses";
pub(crate) const ALIAS: &str = "/responses";
pub const MODEL_DESCRIPTION: &str = "The model to use for the responses WebSocket session.";
const INTERNAL: &str = "Internal server error";
const READ_TIMEOUT: Duration = Duration::from_secs(30);

pub fn decode_responses_ws_auth(
    bytes: &[u8],
    limits: &ApiLimits,
) -> Result<FirstFrame, FirstError> {
    limits.check(ApiBoundariesInput::Json(JsonBoundary {
        known_bytes: bytes.len(),
    }))?;
    FirstFrame::parse(serde_json::from_slice(bytes)?)
}

#[derive(Debug, thiserror::Error)]
enum SocketError {
    #[error("client disconnected")]
    Disconnected,
    #[error("expected a text message")]
    Binary,
    #[error(transparent)]
    Transport(#[from] axum::Error),
    #[error("socket write timed out")]
    Timeout,
}

#[async_trait]
trait Socket: Send + Sync {
    async fn receive(&self) -> Result<String, SocketError>;
    async fn send(&self, text: &str) -> Result<(), SocketError>;
    async fn close(&self, code: u16, reason: &'static str);
}

struct Call<'session> {
    socket: &'session dyn Socket,
    key: &'session UserAPIKeyAuth,
    context: Option<AuthContext>,
    rule: Option<Arc<EntityModelRule>>,
    logging: Arc<StreamLoggingObject>,
    data: Object,
    route_type: RouteType,
}

#[async_trait]
trait Services: Send + Sync {
    async fn authorize(
        &self,
        request: &Request<Bytes>,
        key: &mut UserAPIKeyAuth,
    ) -> Result<(), AdmissionError>;
    async fn route_request(&self, call: &Call<'_>) -> Result<Option<Failure>, Failure>;
    async fn failed(&self, call: &mut Call<'_>, failure: &Failure);
    fn log(&self, message: &'static str);
}

pub(crate) struct Gateway {
    access: Access,
    limits: ApiLimits,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    services: Arc<dyn Services>,
}

impl Gateway {
    async fn first_message(&self, socket: &dyn Socket) -> Option<String> {
        match timeout(READ_TIMEOUT, socket.receive()).await {
            Ok(Ok(text)) => return Some(text),
            Ok(Err(SocketError::Disconnected)) => {}
            Err(_elapsed) => {
                socket
                    .close(1008, "Timed out waiting for first message")
                    .await;
            }
            Ok(Err(SocketError::Transport(_) | SocketError::Binary | SocketError::Timeout)) => {
                self.services
                    .log("Responses WebSocket error reading first message");
                socket.close(1011, INTERNAL).await;
            }
        }
        None
    }

    async fn reject(&self, socket: &dyn Socket, error: &AdmissionError) {
        let reason = match error {
            AdmissionError::First(first) => first.reason(),
            AdmissionError::Unavailable
            | AdmissionError::Access(_)
            | AdmissionError::Common(_)
            | AdmissionError::PreCall(_)
            | AdmissionError::Json(_)
            | AdmissionError::Request(_) => {
                self.services.log("Responses WebSocket pre-call error");
                "Pre-call error"
            }
        };
        let _sent = socket
            .send(&ErrorFrame::text(&error.to_string(), None))
            .await;
        socket.close(1008, reason).await;
    }

    async fn session(
        &self,
        socket: &dyn Socket,
        parts: Parts,
        mut key: UserAPIKeyAuth,
        query: Option<String>,
    ) {
        let Some(text) = self.first_message(socket).await else {
            return;
        };
        let context = parts.extensions.get::<AuthContext>().cloned();
        let rule = parts.extensions.get::<Arc<EntityModelRule>>().cloned();
        let output = match admission::prepare(self, parts, &mut key, query, text).await {
            Ok(data) => data,
            Err(error) => {
                self.reject(socket, &error).await;
                return;
            }
        };
        let mut call = Call {
            socket,
            key: &key,
            data: output.data,
            context,
            rule,
            logging: Arc::new(StreamLoggingObject {
                slot: Mutex::new(Some(StreamLoggingState {
                    logging: output.logging,
                    correlation: CorrelationContext::default(),
                })),
                dispatch: Arc::new(managed::TurnLogging),
            }),
            route_type: RouteType::ResponsesWebsocket,
        };
        match self.services.route_request(&call).await {
            Ok(None) => {}
            Ok(Some(failure)) => self.services.failed(&mut call, &failure).await,
            Err(failure) => {
                self.services.log("Responses WebSocket error");
                let failure_text = ErrorFrame::text(&failure.message, Some(failure.code()));
                let _sent = socket.send(&failure_text).await;
                self.services.failed(&mut call, &failure).await;
                socket.close(1011, INTERNAL).await;
            }
        }
    }
}

fn protocol(header: Option<&str>) -> Option<&str> {
    header?
        .split(',')
        .map(str::trim)
        .find(|offer| !offer.is_empty())
}
