use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use betterlite_http::client_kind::ClientKind;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::limits::body_text::body_text;
use betterlite_http::proxy::stream::BodyStream;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker};
use encoding_rs::mem::{decode_latin1, encode_latin1_lossy};
use encoding_rs::{Encoding, UTF_8};
use futures_util::{Stream, StreamExt as _, TryStreamExt as _, stream::try_unfold};
use http::{HeaderMap, HeaderValue, header::CONTENT_TYPE};
use mime_guess::Mime;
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
            .field("message", &self.diagnostic())
            .finish_non_exhaustive()
    }
}

// What the OpenAI SDK raises: an API status error carries the response facts, Other is text an SDK implementation hands over.
#[derive(Debug, Error)]
pub enum SdkError {
    #[error("{}", .0.diagnostic())]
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

// The transport already limits the body. Logging's aggregate work limit would discard large messages.
fn scrub_value(value: &mut Value, keys: &SensitiveDataMasker, redactor: &Redactor) {
    let scrub = |item: &mut Value| scrub_value(item, keys, redactor);
    match value {
        Value::Object(fields) => fields.iter_mut().for_each(|(key, field)| {
            let name = key.to_lowercase().replace(['_', '-'], "");
            if keys.is_sensitive_key(key, &[]) || keys.sensitive_patterns.contains(&name) {
                *field = Value::String(REDACTED.to_owned());
            } else if let Value::String(text) = field {
                *text = redactor.redact_structured_value(Some(key), text);
            } else {
                scrub(field);
            }
        }),
        Value::Array(items) => items.iter_mut().for_each(scrub),
        Value::String(text) => *text = redactor.redact_string(text),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

// The SDK reads type, param and code from body["error"] when it is a mapping and from the body otherwise
fn error_fields(body: &Value) -> (Option<String>, Option<String>, Option<String>) {
    let data = body.get("error").unwrap_or(body);
    let text = |name: &str| data.get(name).and_then(Value::as_str).map(str::to_owned);
    (text("type"), text("param"), text("code"))
}

fn charset(headers: &HeaderMap) -> Option<&'static Encoding> {
    let content_type = headers.get(CONTENT_TYPE)?.to_str().ok()?;
    let mime = content_type.parse::<Mime>().ok()?;
    let parameter = mime.get_param("charset");
    Encoding::for_label(parameter.map_or("utf-8", |name| name.as_str()).as_bytes())
}

impl StatusError {
    // The SDK's string slot carries one code point per octet until the stream's redactor is available.
    #[must_use]
    pub fn pending(status: u16, headers: HeaderMap, body: &[u8]) -> Self {
        Self {
            status: Some(status),
            message: format!("\0{}", decode_latin1(body)),
            headers,
            error_type: None,
            param: None,
            code: None,
        }
    }
    fn diagnostic(&self) -> &str {
        self.message
            .strip_prefix('\0')
            .map_or(self.message.as_str(), |_| REDACTED)
    }
    pub fn response(&mut self, redactor: &Redactor) -> (Vec<u8>, Json) {
        let (Some(status), Some(raw)) = (self.status, self.message.strip_prefix('\0')) else {
            return (Vec::new(), Json::Null);
        };
        let mut content = encode_latin1_lossy(raw).into_owned();
        let text = body_text(&self.headers, &content).unwrap_or_default();
        let Ok(original) = serde_json::from_str::<Value>(&text) else {
            self.message = format!("Error code: {status}");
            return (Vec::new(), Json::Null);
        };
        let mut safe = original.clone();
        let keys = SensitiveDataMasker::with_patterns(["apikey", "sessiontoken"], ["cost"]);
        scrub_value(&mut safe, &keys, redactor);
        (self.error_type, self.param, self.code) = error_fields(&safe);
        let rendered = safe.to_string();
        self.message = format!("Error code: {status} - {rendered}");
        if original != safe {
            if let Some(codec) = charset(&self.headers)
                && (codec == UTF_8 || codec.is_single_byte())
                && let (bytes, _, false) = codec.encode(&rendered)
            {
                content = bytes.into_owned();
            } else {
                let mime = HeaderValue::from_static("application/json; charset=utf-8");
                self.headers.insert(CONTENT_TYPE, mime);
                content = rendered.into_bytes();
            }
        }
        (content, serde_json::from_value(safe).unwrap_or(Json::Null))
    }
}

#[must_use]
pub fn status_error(status: u16, headers: HeaderMap, body: &[u8]) -> SdkError {
    let mut details = StatusError::pending(status, headers, body);
    if let Ok(redactor) = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH) {
        let _body = details.response(&redactor);
    } else {
        REDACTED.clone_into(&mut details.message);
    }
    SdkError::Status(Box::new(details))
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
        if status >= 400 {
            let pending = StatusError::pending(status, headers, &error);
            return Err(SdkError::Status(Box::new(pending)));
        }
        Err(status_error(status, headers, &error))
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
