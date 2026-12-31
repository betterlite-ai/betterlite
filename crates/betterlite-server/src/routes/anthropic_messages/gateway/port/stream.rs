use std::str::from_utf8;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::entry::MessagesExecuteStream;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_stream::registry::StreamRegistry;
use betterlite_core::api::messages_native_stream::{
    ClientRelay, MessagesChunkSource, RelayConfigError, RelayLimits,
};
use betterlite_core::api::messages_sse_events::stream::MessagesProviderStream;
use betterlite_core::api::messages_stream_logging::seams::ReportedFailure;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_logging::logging_state::LoggingState;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::FailureContext;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use super::super::GatewayParts;
use super::super::host::GatewayHost;
use super::super::stream_logging::{GatewayStreamSeams, StreamLog};
use super::{NativeRequest, PortError};
use crate::app::inference::failure_logging::FailureExit;

pub(in super::super) struct StreamServices {
    pub(in super::super) failure: Arc<FailureExit>,
    pub(in super::super) registry: Arc<StreamRegistry>,
    pub(in super::super) limits: Result<RelayLimits, RelayConfigError>,
}

impl NativeRequest {
    pub(in super::super) fn new(
        parts: &GatewayParts,
        host: Arc<GatewayHost>,
        logging: Option<Arc<Mutex<LoggingState>>>,
        superseded: Arc<AtomicBool>,
    ) -> Self {
        let streams = parts
            .polyfill
            .as_ref()
            .ok()
            .and_then(|polyfill| polyfill.logging.as_ref())
            .map(|wiring| Arc::clone(&wiring.streams));
        Self {
            host,
            logging,
            shared: Weak::clone(&parts.shared),
            superseded,
            streams,
        }
    }
}

type Reads = BoxStream<'static, Result<Vec<u8>, HttpError>>;

struct Upstream {
    inner: Reads,
    first: Option<Arc<GatewayStreamSeams>>,
}

impl MessagesChunkSource for Upstream {}

#[async_trait]
impl MessagesProviderStream for Upstream {
    type Error = ReportedFailure;

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, Self::Error> {
        let bytes = self
            .inner
            .next()
            .await
            .transpose()
            .map_err(|error| ReportedFailure {
                kind: "InternalServerError".to_owned(),
                message: error.to_string(),
            })?;
        if bytes.is_some()
            && let Some(seams) = self.first.take()
        {
            seams.first_chunk();
        }
        Ok(bytes)
    }
}

enum HostSseStream {
    Logged(ClientRelay<GatewayStreamSeams, ReportedFailure>),
    Unlogged(Upstream),
}

pub(in super::super) fn host_stream(
    inner: Reads,
    log: Option<StreamLog>,
) -> Box<dyn MessagesExecuteStream> {
    let source = Upstream {
        inner,
        first: log.as_ref().map(|logging| Arc::clone(&logging.seams)),
    };
    match log {
        Some(logging) => Box::new(HostSseStream::Logged(logging.relay().start(source).relay)),
        None => Box::new(HostSseStream::Unlogged(source)),
    }
}

#[async_trait]
impl MessagesExecuteStream for HostSseStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        let next = match self {
            Self::Logged(relay) => relay
                .next_client_chunk()
                .await
                .map_err(Arc::unwrap_or_clone),
            Self::Unlogged(source) => source.next_chunk().await,
        };
        next.map_err(|error| {
            MessagesExecuteError::Raised(Box::new(RaisedException {
                class: error.kind,
                message: error.message,
                status: Some(500_u16),
                kind: None,
                param: None,
                code: None,
            }))
        })
    }
}

pub(super) async fn answer<F>(
    response: StreamResponse,
    request: &NativeRequest,
    context: &FailureContext<'_>,
    classify: F,
) -> Result<MessagesEntryResult, PortError>
where
    F: FnOnce(u16, &str) -> NativeMessagesFailure + Send,
{
    let limits = &request.host.anthropic.client.limits;
    let status = response.response.status().as_u16();
    if status >= 400_u16 {
        let upstream = response
            .buffered(limits.body_bytes)
            .await
            .map_err(|error| context.transport(&error).into_native())?;
        return Err(Box::new(classify(
            status,
            from_utf8(&upstream.body).unwrap_or(""),
        )));
    }
    if let Some(state) = &request.logging {
        let head = UpstreamResponse {
            status,
            headers: response.response.headers().clone(),
            body: Vec::new(),
        };
        state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .httpx_response = Some(head);
    }
    Ok(MessagesEntryResult::Stream(host_stream(
        response.body_stream(),
        StreamLog::start(request),
    )))
}
