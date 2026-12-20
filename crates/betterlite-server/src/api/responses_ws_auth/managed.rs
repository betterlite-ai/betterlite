use std::collections::VecDeque;
use std::sync::Arc;

use super::live::ModelSource;
use crate::state::ServerState;
use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, BodyDataStream};
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_auth::key_context::model_access::KeyModelAuthorizer as _;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_ws_history::{
    Connection, FrameSink, ManagedResponsesWebSocket, WsDeps,
    call_kwargs::build_base_call_kwargs,
    error::FrameSinkError,
    provider::{ProviderResolution, ProviderResolutionFailure},
    serialization::serialize_chunk,
};
use betterlite_core::api::responses_ws_managed::{
    provider::{ProviderCallError, ProviderChunk, ResponsesStream, ResponsesStreaming},
    run::{FrameReceiveError, FrameSource, run},
};
use betterlite_logging::passthrough_stream_logging::object::{
    StreamSuccessCall, StreamSuccessDispatch,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::stream::{SseError, SseParser};
use futures_util::StreamExt as _;
use http::{Request, StatusCode, header};
use thiserror::Error;
use tower::ServiceExt as _;

use super::{Call, PATH, Socket, SocketError};
use crate::auth::auth_identity::AuthContext;

pub(super) struct TurnLogging;

// Each managed turn dispatches its own success handlers in the Responses POST service.
#[async_trait]
impl StreamSuccessDispatch for TurnLogging {
    async fn dispatch_success(&self, call: StreamSuccessCall<'_>) {
        tracing::debug!(
            cache_hit = call.cache_hit,
            "Responses WebSocket turn complete"
        );
    }
}

struct Frames<'session>(&'session dyn Socket);

#[async_trait]
impl FrameSink for Frames<'_> {
    async fn send_text(&self, frame: &str) -> Result<(), FrameSinkError> {
        self.0.send(frame).await.map_err(|error| FrameSinkError {
            message: error.to_string(),
        })
    }
}

#[async_trait]
impl FrameSource for Frames<'_> {
    type Error = SocketError;
    async fn receive_text(&mut self) -> Result<String, FrameReceiveError<Self::Error>> {
        self.0
            .receive()
            .await
            .map_err(FrameReceiveError::Disconnected)
    }
}

pub(super) struct Selected(pub(super) String);
impl ProviderResolution for Selected {
    fn resolve(&self, model: &str) -> Result<String, ProviderResolutionFailure> {
        Ok(self
            .0
            .split_once('/')
            .map_or(model, |(name, _model)| name)
            .to_owned())
    }
}

pub(super) async fn serve(
    call: &Call<'_>,
    deployment: &ChatDeployment,
    router: &Router,
    state: &ServerState,
) {
    let connection = Connection {
        websocket: Frames(call.socket),
        model: deployment.model_group.clone(),
        logging_obj: Arc::clone(&call.logging),
        user_api_key_dict: Some(call.key.clone()),
        litellm_metadata: None,
        api_key: None,
        api_base: None,
        timeout: None,
        custom_llm_provider: None,
        first_message: call
            .data
            .get("first_message")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        quota_callbacks: None,
        kwargs: JsonObject::new(),
    };
    let clock = state.executor.clock;
    let next_id = state.executor.next_id;
    let deps = WsDeps {
        resolver: Arc::new(Selected(deployment.litellm_model.clone())),
        clock: Arc::new(move || i64::try_from(clock()).unwrap_or(i64::MAX)),
        ids: Arc::new(move || next_id().simple().to_string()),
        serializer: Arc::new(serialize_chunk),
    };
    let mut handler = ManagedResponsesWebSocket::new(connection, deps);
    let provider = Turns {
        router,
        context: call.context.as_ref(),
        authorized: &deployment.model_group,
        key: call.key,
        source: ModelSource {
            state,
            rule: call.rule.as_deref(),
            route: PATH,
        },
    };
    run(&mut handler, &provider, Frames(call.socket)).await;
}

pub(super) struct Turns<'session> {
    pub(super) key: &'session UserAPIKeyAuth,
    pub(super) source: ModelSource<'session>,
    pub(super) router: &'session Router,
    pub(super) context: Option<&'session AuthContext>,
    pub(super) authorized: &'session str,
}

#[derive(Debug, Error)]
pub(super) enum TurnError {
    #[error(transparent)]
    Model(#[from] EntityModelAccessError),
    #[error("Responses request failed with {0}")]
    Status(StatusCode),
    #[error(transparent)]
    Request(#[from] http::Error),
    #[error(transparent)]
    Body(#[from] axum::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Sse(#[from] SseError),
}

impl Turns<'_> {
    async fn post(&self, model: &str, kwargs: &JsonObject) -> Result<Events, TurnError> {
        if self.authorized != model {
            let requested = RequestedModels::One(model.to_owned());
            self.source.authorize(&requested, self.key).await?;
        }
        let mut data = build_base_call_kwargs(kwargs);
        data.insert("model".to_owned(), Json::Text(model.to_owned()));
        let mut request = Request::post(PATH)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&data)?))?;
        if let Some(context) = self.context {
            request.extensions_mut().insert(context.clone());
        }
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .unwrap_or_else(|never| match never {});
        if !response.status().is_success() {
            return Err(TurnError::Status(response.status()));
        }
        Ok(Events {
            body: response.into_body().into_data_stream(),
            parser: SseParser::default(),
            pending: VecDeque::new(),
        })
    }
}

#[async_trait]
impl ResponsesStreaming for Turns<'_> {
    type Error = TurnError;
    type Stream = Events;
    async fn stream(
        &self,
        model: &str,
        call_kwargs: &JsonObject,
    ) -> Result<Self::Stream, ProviderCallError<Self::Error>> {
        self.post(model, call_kwargs)
            .await
            .map_err(ProviderCallError::Call)
    }
}

pub(super) struct Events {
    body: BodyDataStream,
    parser: SseParser,
    pending: VecDeque<Vec<u8>>,
}

impl Events {
    async fn read(&mut self) -> Result<Option<ProviderChunk>, TurnError> {
        loop {
            if let Some(payload) = self.pending.pop_front() {
                if payload == b"[DONE]" {
                    return Ok(None);
                }
                return Ok(Some(ProviderChunk::Json(serde_json::from_slice(&payload)?)));
            }
            if let Some(bytes) = self.body.next().await {
                self.pending.extend(self.parser.push(&bytes?)?);
            } else {
                self.pending.extend(self.parser.finish());
                if self.pending.is_empty() {
                    return Ok(None);
                }
            }
        }
    }
}

#[async_trait]
impl ResponsesStream for Events {
    type Error = TurnError;
    async fn next_chunk(
        &mut self,
    ) -> Result<Option<ProviderChunk>, ProviderCallError<Self::Error>> {
        self.read().await.map_err(ProviderCallError::Stream)
    }
}
