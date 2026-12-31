use std::error::Error as StdError;
use std::io::{Error as IoError, ErrorKind};
use std::iter::successors;
use std::str::from_utf8;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::entry::MessagesExecuteStream;
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_stream::registry::StreamRegistry;
use betterlite_core::api::messages_native_stream::{
    MessagesChunkSource, RelayConfigError, RelayLimits,
};
use betterlite_core::api::messages_sse_events::stream::MessagesProviderStream;
use betterlite_core::api::messages_stream_logging::seams::ReportedFailure;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_logging::logging_state::LoggingState;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::FailureContext;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use h2::Error as H2Error;
use hyper::Error as HyperError;
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::super::GatewayParts;
use super::super::host::GatewayHost;
use super::super::stream_logging::{GatewayStreamSeams, StreamLog};
use super::{NativeRequest, PortError};
use crate::app::inference::failure_logging::FailureExit;
use crate::routes::anthropic_messages::raised;

pub(in super::super) struct StreamServices {
    pub(in super::super) failure: Arc<FailureExit>,
    pub(in super::super) registry: Arc<StreamRegistry>,
    pub(in super::super) limits: Result<RelayLimits, RelayConfigError>,
    pub(in super::super) httpx: bool,
    pub(in super::super) next_id: fn() -> Uuid,
}

impl NativeRequest {
    pub(in super::super) fn new(
        parts: &GatewayParts,
        host: Arc<GatewayHost>,
        logging: Option<Arc<Mutex<LoggingState>>>,
        superseded: Arc<AtomicBool>,
    ) -> Self {
        let streams = parts
            .bridge_logging()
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
    httpx: bool,
    status: Arc<OnceCell<u16>>,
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
            .map_err(|error| read_failure(&error, &self.status, self.httpx))?;
        if bytes.is_some()
            && let Some(seams) = self.first.take()
        {
            seams.first_chunk();
        }
        Ok(bytes)
    }
}

// A failed body read can have no status even when the response head was successful.
fn read_failure(error: &HttpError, status: &OnceCell<u16>, httpx: bool) -> ReportedFailure {
    let class = match error {
        HttpError::Timeout => "ReadTimeout",
        HttpError::Request(source) => {
            if let Some(code) = source.status() {
                let _set = status.set(code.as_u16());
            }
            if source.is_timeout() {
                "ReadTimeout"
            } else if httpx
                && successors(source.source(), |&cause| cause.source()).any(protocol_failure)
            {
                "RemoteProtocolError"
            } else {
                "ReadError"
            }
        }
        HttpError::Client(_)
        | HttpError::TooLarge { .. }
        | HttpError::InvalidProxyUrl { .. }
        | HttpError::UnsupportedProxyScheme { .. }
        | HttpError::DotSegment { .. }
        | HttpError::Required { .. } => "ReadError",
    };
    ReportedFailure {
        kind: class.to_owned(),
        message: error.to_string(),
    }
}

fn protocol_failure(cause: &(dyn StdError + 'static)) -> bool {
    if let Some(frame) = cause.downcast_ref::<H2Error>() {
        return frame.is_remote();
    }
    if let Some(http) = cause.downcast_ref::<HyperError>() {
        return http.is_parse() || http.is_incomplete_message();
    }
    let Some(read) = cause.downcast_ref::<IoError>() else {
        return false;
    };
    if read.kind() == ErrorKind::UnexpectedEof {
        return true;
    }
    // Hyper exposes chunk framing failures as I/O errors with the same kinds as TLS failures.
    if !matches!(
        read.kind(),
        ErrorKind::InvalidInput | ErrorKind::InvalidData
    ) {
        return false;
    }
    let mut detail = read.to_string();
    detail.make_ascii_lowercase();
    let framing = [
        "invalid chunk ",
        "chunk trailers ",
        "chunk extensions ",
        "invalid trailer ",
        "invalid header ",
    ];
    framing.into_iter().any(|prefix| detail.starts_with(prefix))
        || matches!(
            detail.as_str(),
            "partial header" | "invalid new line" | "too many headers"
        )
}

struct HostSseStream<S> {
    inner: S,
    pending: Option<PendingLog>,
}

struct PendingLog {
    seams: Arc<GatewayStreamSeams>,
    superseded: Arc<AtomicBool>,
}

impl<S> HostSseStream<S> {
    fn finish(&mut self, teardown: bool) {
        if let Some(log) = self.pending.take()
            && !log.superseded.load(Ordering::Acquire)
        {
            let parking = if teardown {
                None
            } else {
                log.seams.armed_parking()
            };
            log.seams.submit(parking.as_deref());
        }
    }
}

impl<S> Drop for HostSseStream<S> {
    fn drop(&mut self) {
        self.finish(true);
    }
}

pub(in super::super) fn host_stream(
    inner: Reads,
    log: Option<StreamLog>,
) -> Box<dyn MessagesExecuteStream> {
    let source = Upstream {
        inner,
        httpx: log.as_ref().is_some_and(|logging| logging.services.httpx),
        status: log.as_ref().map_or_else(Arc::default, |logging| {
            Arc::clone(&logging.seams.failure_status)
        }),
        first: log.as_ref().map(|logging| Arc::clone(&logging.seams)),
    };
    match log {
        Some(logging) => {
            let seams = Arc::clone(&logging.seams);
            seams.arm_failure_hook();
            seams.defer();
            let relay = logging.relay();
            let pending = PendingLog {
                seams,
                superseded: Arc::clone(&relay.superseded),
            };
            Box::new(HostSseStream {
                inner: relay.start(source).relay,
                pending: Some(pending),
            })
        }
        None => Box::new(HostSseStream {
            inner: source,
            pending: None,
        }),
    }
}

#[async_trait]
impl<S> MessagesExecuteStream for HostSseStream<S>
where
    S: MessagesProviderStream<Error = ReportedFailure> + Send,
{
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        let chunk = self
            .inner
            .next_chunk()
            .await
            .map_err(|error| raised("InternalServerError", error.message, Some(500_u16)))?;
        if chunk.is_none() {
            self.finish(false);
        }
        Ok(chunk)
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
