use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use betterlite_http::client_kind::ClientKind;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::limits::body_text::body_text;
use betterlite_http::proxy::stream::BodyStream;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::logging_privacy::credentials::scrub_value;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use encoding_rs::UTF_8;
use encoding_rs::mem::{decode_latin1, encode_latin1_lossy};
use futures_util::{Stream, StreamExt as _, TryStreamExt as _, stream::try_unfold};
use http::HeaderMap;
use secrecy::SecretString;
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::time::timeout;

use crate::speech::result::read_error_body;
use crate::stream::SseError;

// Which httpx client the handler hands the SDK constructor
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpClientSource {
    ClientSession,
    AClientSession,
    AsyncHttpClient,
}

#[derive(Debug, Clone)]
pub struct SdkArguments {
    pub api_key: Option<SecretString>,
    pub base_url: Option<String>,
    pub timeout: f64,
    pub max_retries: Option<i64>,
    pub organization: Option<String>,
    pub http_client: HttpClientSource,
}

// An APIStatusError's facts; header values may carry credentials, so Debug prints none of them
pub struct StatusError {
    pub status: Option<u16>,
    pub message: String,
    pub headers: HeaderMap,
    pub error_type: Option<String>,
    pub param: Option<String>,
    pub code: Option<String>,
}

impl fmt::Debug for StatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StatusError")
            .field("status", &self.status)
            .field("message", &self.message)
            .finish_non_exhaustive()
    }
}

// What the OpenAI SDK raises: an API status error carries the response facts, Other is text an SDK implementation hands over.
#[derive(Debug, Error)]
pub enum SdkError {
    #[error("{}", .0.message)]
    Status(Box<StatusError>),
    #[error("the answer is not a completion: {0}")]
    Decode(#[source] serde_json::Error),
    #[error(transparent)]
    Sse(#[from] SseError),
    #[error("{message}")]
    Other { message: String },
}

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Vec<u8>, SdkError>> + Send>>;

// A `completions.with_raw_response.create(**data)` answer before `.parse()` reads it
pub enum RawCompletion {
    Buffered {
        status: u16,
        headers: HeaderMap,
        body: Vec<u8>,
    },
    Stream {
        status: u16,
        headers: HeaderMap,
        body: ByteStream,
    },
}

// What `.parse()` returns: the Completion model or the SDK's chunk iterator
pub enum ParsedCompletion {
    Buffered(Box<super::reply::CompletionReply>),
    Stream(ByteStream),
}

// The SDK reads type, param and code from body["error"] when it is a mapping and from the body otherwise
fn error_fields(body: &[u8]) -> (Option<String>, Option<String>, Option<String>) {
    let Ok(Value::Object(mut fields)) = serde_json::from_slice::<Value>(body) else {
        return (None, None, None);
    };
    let data = match fields.remove("error") {
        Some(Value::Object(inner)) => inner,
        Some(_other) => return (None, None, None),
        None => fields,
    };
    let text = |name: &str| data.get(name).and_then(Value::as_str).map(str::to_owned);
    (text("type"), text("param"), text("code"))
}

fn decoded(headers: &HeaderMap, body: &[u8]) -> String {
    body_text(headers, body)
        .unwrap_or_else(|_source| UTF_8.decode_without_bom_handling(body).0.into_owned())
}

impl StatusError {
    // The string slot in the transport holds one code point per octet until the SDK decodes it.
    fn stream_body(&self) -> (Vec<u8>, String) {
        let bytes = encode_latin1_lossy(&self.message).into_owned();
        let text = decoded(&self.headers, &bytes);
        (bytes, text)
    }

    #[must_use]
    pub fn redacted_body(&self, redactor: &Redactor) -> (Vec<u8>, Json) {
        let (mut content, text) = self.stream_body();
        let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
            let safe = redactor.redact_string(&text);
            if safe != text {
                content = safe.as_bytes().to_vec();
            }
            return (content, Json::Text(safe));
        };
        let mut safe = parsed.clone();
        scrub_value(&mut safe, redactor);
        if safe != parsed {
            content = safe.to_string().into_bytes();
        }
        let body = serde_json::from_value(safe).unwrap_or(Json::Null);
        (content, body)
    }

    // Async provider refusals carry raw content, while redirects and local deadlines already have an SDK diagnostic.
    #[must_use]
    pub fn stream_message(&self) -> String {
        match self.status {
            Some(408) if self.headers.is_empty() => self.message.clone(),
            Some(status @ 400..) => format!("Error code: {status} - {}", self.stream_body().1),
            Some(_) | None => self.message.clone(),
        }
    }
}

#[must_use]
pub fn status_error(status: u16, headers: HeaderMap, body: &[u8]) -> SdkError {
    let text = decoded(&headers, body);
    let message = format!("Error code: {status} - {text}");
    response_error(status, headers, body, message)
}

#[must_use]
pub fn stream_error(status: u16, headers: HeaderMap, body: &[u8]) -> SdkError {
    if status < 400 {
        return status_error(status, headers, body);
    }
    response_error(status, headers, body, decode_latin1(body).into_owned())
}

fn response_error(status: u16, headers: HeaderMap, body: &[u8], message: String) -> SdkError {
    let (error_type, param, code) = error_fields(body);
    SdkError::Status(Box::new(StatusError {
        status: Some(status),
        message,
        headers,
        error_type,
        param,
        code,
    }))
}

// LiteLLM maps an httpx deadline or connect timeout to a 408, streamed or buffered.
impl From<TransportError> for SdkError {
    fn from(source: TransportError) -> Self {
        if let TransportError::Deadline(_) | TransportError::ConnectTimeout(_) = source {
            return status_error(408, HeaderMap::new(), b"Request timed out.");
        }
        Self::Other {
            message: source.to_string(),
        }
    }
}

impl RawCompletion {
    pub(crate) async fn streamed(
        status: u16,
        headers: HeaderMap,
        stream: BodyStream,
        read_timeout: Duration,
        routed_async: bool,
    ) -> Result<Self, SdkError> {
        if !routed_async && status >= 400 {
            let error = read_error_body(stream).await;
            return Err(status_error(status, headers, &error));
        }
        let reads = try_unfold(stream, move |mut input| async move {
            let next = timeout(read_timeout, input.next()).await;
            let chunk = next.map_err(SseError::Timeout)?.transpose();
            Ok(chunk.map_err(SseError::Body)?.map(|bytes| (bytes, input)))
        });
        let mut body: ByteStream = reads.boxed();
        if !routed_async || (200..300).contains(&status) {
            return Ok(Self::Stream {
                status,
                headers,
                body,
            });
        }
        let limit = 0x0010_0000;
        let mut error = Vec::new();
        while let Some(bytes) = body.try_next().await? {
            if error.len().saturating_add(bytes.len()) > limit {
                return Err(SdkError::Sse(SseError::Body(HttpError::TooLarge { limit })));
            }
            error.extend(bytes);
        }
        Err(stream_error(status, headers, &error))
    }

    pub fn parse(self) -> Result<ParsedCompletion, SdkError> {
        match self {
            Self::Buffered {
                status,
                headers,
                body,
            } => {
                if status >= 400 {
                    return Err(status_error(status, headers, &body));
                }
                let reply = serde_json::from_slice(&body).map_err(SdkError::Decode)?;
                Ok(ParsedCompletion::Buffered(Box::new(reply)))
            }
            Self::Stream {
                status,
                headers,
                body,
            } => {
                if status >= 400 {
                    return Err(status_error(status, headers, &[]));
                }
                Ok(ParsedCompletion::Stream(body))
            }
        }
    }
}

// The message the OpenAI SDK raises when it has no API key to send
#[must_use]
pub fn missing_api_key() -> SdkError {
    SdkError::Other {
        message: "The api_key client option must be set either by passing api_key to the client or by setting the OPENAI_API_KEY environment variable".to_owned(),
    }
}

pub trait TextCompletionSdk: Send + Sync {
    fn kind(&self) -> ClientKind;

    fn create(
        &self,
        data: &Map<String, Value>,
    ) -> impl Future<Output = Result<RawCompletion, SdkError>> + Send;
}

pub trait ClientConstructor: Sync {
    type Client: TextCompletionSdk;

    // Ok(None) is an SDK that could not be built, such as one without any API key
    fn construct(
        &self,
        arguments: &SdkArguments,
        kind: ClientKind,
    ) -> Result<Option<Self::Client>, SdkError>;
}
