use std::collections::HashSet;
use std::fmt::Display;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::{CompletionExecutor, CompletionSend, log::TracingCompletionLog};
use crate::text_completion_transport::{
    error::{TextCompletionError, TextCompletionFailure},
    stream::{StreamState, tracked_stream},
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use futures_util::{StreamExt as _, future::BoxFuture, stream};
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Map, Value};
use tokio::time::timeout as with_timeout;
use url::Url;

use crate::text_completion_transport::sdk::{
    ClientConstructor, RawCompletion, SdkArguments, SdkError, TextCompletionSdk, status_error,
};
use betterlite_http::client_kind::ClientKind;
use betterlite_models::controls::multipart::{self, DEFAULT_MAX_RECURSE_DEPTH};

pub mod headers;
use headers::{HeaderSecret, Headers, header_value};
const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
pub const ASYNC_CREATE: &str = "AsyncCompletions.create()";
const KEYWORDS: &str = "model prompt best_of echo frequency_penalty logit_bias logprobs max_tokens n presence_penalty seed stop stream stream_options suffix temperature top_p user extra_headers extra_query extra_body timeout";

// The provider answer the route needs besides the body it already got from the transport
#[derive(Debug, Clone, Default)]
pub struct UpstreamFacts {
    pub headers: HeaderMap,
    pub elapsed: Duration,
    pub per_read_timeout: bool,
}

// The OpenAI SDK over betterlite's pooled outbound client; max_retries is not applied because the pool never retries
pub struct HttpCompletionConstructor {
    pub client: ProxiedClient,
    pub authorization: Option<SecretString>,
    pub facts: Arc<Mutex<Option<UpstreamFacts>>>,
}

impl ClientConstructor for HttpCompletionConstructor {
    type Client = HttpCompletionSdk;

    fn construct(
        &self,
        arguments: &SdkArguments,
        kind: ClientKind,
    ) -> Result<Option<Self::Client>, SdkError> {
        // a deployment without a credential fails the way the SDK's own missing-key error does
        let Some(authorization) = self.authorization.clone() else {
            return Ok(None);
        };
        let timeout =
            Duration::try_from_secs_f64(arguments.timeout).map_err(|_source| SdkError::Other {
                message: format!(
                    "the completion timeout {} is not a duration",
                    arguments.timeout
                ),
            })?;
        Ok(Some(HttpCompletionSdk {
            client: self.client.clone(),
            kind,
            authorization,
            base_url: arguments
                .base_url
                .clone()
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned()),
            organization: arguments.organization.clone(),
            timeout,
            facts: Arc::clone(&self.facts),
            extra: Headers::new(),
        }))
    }
}

#[derive(Clone)]
pub struct HttpCompletionSdk {
    client: ProxiedClient,
    kind: ClientKind,
    authorization: SecretString,
    base_url: String,
    organization: Option<String>,
    timeout: Duration,
    facts: Arc<Mutex<Option<UpstreamFacts>>>,
    extra: Headers,
}

struct Prepared {
    url: Url,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl HttpCompletionSdk {
    fn prepare(&self, data: &Map<String, Value>) -> Result<Prepared, SdkError> {
        let accepted = |key: &str| KEYWORDS.split_whitespace().any(|name| name == key);
        if let Some(name) = data.keys().find(|key| !accepted(key)) {
            let method = match self.kind {
                ClientKind::Asynchronous => ASYNC_CREATE,
                ClientKind::Sync => "Completions.create()",
            };
            return Err(SdkError::Other {
                message: format!("{method} got an unexpected keyword argument '{name}'"),
            });
        }
        let mut payload = data.clone();
        // the SDK reads extra_headers as request options, so they never become part of the JSON body
        let extra = payload.remove("extra_headers");
        let query = payload.remove("extra_query");
        // the SDK merges extra_body over the JSON body it builds, so its fields reach the provider at the top level
        if let Some(Value::Object(fields)) = payload.remove("extra_body") {
            payload.extend(fields);
        }
        let base = self.base_url.trim_end_matches('/');
        let mut url =
            Url::parse(&format!("{base}/completions")).map_err(|source| SdkError::Other {
                message: format!("the completion base URL is not a URL: {source}"),
            })?;
        if let Some(value) = query {
            let fields = serde_json::from_value(value).map_err(sdk_other)?;
            let pairs = multipart::serialize_multipart_fields(&fields, DEFAULT_MAX_RECURSE_DEPTH);
            for field in pairs.map_err(sdk_other)? {
                url.query_pairs_mut().append_pair(&field.name, &field.value);
            }
        }
        let headers = self.request_headers(extra)?;
        let body =
            serde_json::to_vec(&Value::Object(payload)).map_err(|source| SdkError::Other {
                message: format!("the completion request could not be written as JSON: {source}"),
            })?;
        Ok(Prepared { url, headers, body })
    }

    fn request_headers(&self, extra: Option<Value>) -> Result<HeaderMap, SdkError> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            AUTHORIZATION,
            header_value("authorization", self.authorization.expose_secret())?,
        );
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        if let Some(organization) = &self.organization {
            headers.insert(
                HeaderName::from_static("openai-organization"),
                header_value("openai-organization", organization)?,
            );
        }
        let fields: Vec<(String, HeaderSecret)> = match extra.unwrap_or_default() {
            fields @ Value::Object(_) => serde_json::from_value::<Headers>(fields)
                .map_err(sdk_other)?
                .into_iter()
                .collect(),
            pairs @ Value::Array(_) => serde_json::from_value(pairs).map_err(sdk_other)?,
            Value::Bool(_) | Value::Null | Value::Number(_) | Value::String(_) => Vec::new(),
        };
        let mut overridden = HashSet::new();
        let legacy = fields.iter().map(|(name, value)| (name, value));
        for (name, value) in legacy.chain(self.extra.iter()) {
            let header_name =
                HeaderName::try_from(name.as_str()).map_err(|source| SdkError::Other {
                    message: format!("the extra header name {name} is not valid: {source}"),
                })?;
            if overridden.insert(header_name.clone()) {
                headers.remove(&header_name);
            }
            headers
                .try_append(header_name, header_value(name, value.0.expose_secret())?)
                .map_err(sdk_other)?;
        }
        Ok(headers)
    }
}

impl TextCompletionSdk for HttpCompletionSdk {
    fn kind(&self) -> ClientKind {
        self.kind
    }

    fn create(
        &self,
        data: &Map<String, Value>,
    ) -> impl Future<Output = Result<RawCompletion, SdkError>> + Send {
        let prepared = self.prepare(data);
        let streamed = matches!(data.get("stream"), Some(Value::Bool(true)));
        async move {
            if streamed && let Err(SdkError::Other { message }) = prepared {
                let error = match self.kind {
                    ClientKind::Sync => status_error(500, HeaderMap::new(), message.as_bytes()),
                    ClientKind::Asynchronous => SdkError::Other { message },
                };
                return Ok(RawCompletion::Stream {
                    status: 200,
                    headers: HeaderMap::new(),
                    body: stream::iter([Err(error)]).boxed(),
                });
            }
            let Prepared { url, headers, body } = prepared?;
            let request = OutboundRequest {
                method: Method::POST,
                url,
                query: Vec::new(),
                headers,
                body: RequestBody::Json(body),
                deadline: self.timeout,
            };
            if streamed {
                streamed_completion(&self.client, request, &self.facts).await
            } else {
                buffered_completion(&self.client, request, &self.facts).await
            }
        }
    }
}

// The SDK's chunk iterator: the response headers are recorded before the bytes stream in.
async fn streamed_completion(
    client: &ProxiedClient,
    mut request: OutboundRequest,
    facts: &Mutex<Option<UpstreamFacts>>,
) -> Result<RawCompletion, SdkError> {
    let limit = request.deadline;
    let settings = facts.lock().unwrap_or_else(PoisonError::into_inner).take();
    let routed_async = settings.is_some_and(|options| options.per_read_timeout);
    if routed_async {
        request.deadline = Duration::MAX;
    }
    let started = Instant::now();
    let response = match with_timeout(limit, client.send(request)).await {
        Ok(Ok(response)) => response,
        Err(_) | Ok(Err(TransportError::Deadline(_) | TransportError::ConnectTimeout(_))) => {
            return Err(status_error(408, HeaderMap::new(), b"Request timed out."));
        }
        Ok(Err(error)) => return Err(sdk_other(error)),
    };
    let elapsed = started.elapsed();
    let status = response.response.status().as_u16();
    let headers = response.response.headers().clone();
    record_facts(facts, &headers, elapsed);
    RawCompletion::streamed(status, headers, response.body_stream(), limit, routed_async).await
}

async fn buffered_completion(
    client: &ProxiedClient,
    request: OutboundRequest,
    facts: &Mutex<Option<UpstreamFacts>>,
) -> Result<RawCompletion, SdkError> {
    let started = Instant::now();
    let response = client.send_buffered(request).await.map_err(sdk_other)?;
    record_facts(facts, &response.headers, started.elapsed());
    Ok(RawCompletion::Buffered {
        status: response.status,
        headers: response.headers,
        body: response.body,
    })
}

fn record_facts(facts: &Mutex<Option<UpstreamFacts>>, headers: &HeaderMap, elapsed: Duration) {
    *facts.lock().unwrap_or_else(PoisonError::into_inner) = Some(UpstreamFacts {
        headers: headers.clone(),
        elapsed,
        per_read_timeout: false,
    });
}

fn sdk_other<E>(source: E) -> SdkError
where
    E: Display,
{
    SdkError::Other {
        message: source.to_string(),
    }
}
pub type PendingStream =
    BoxFuture<'static, Result<StreamState<TextCompletionError>, TextCompletionFailure>>;
pub fn prepare_stream(
    executor: &CompletionExecutor,
    mut call: CompletionSend<'_>,
) -> Result<PendingStream, TextCompletionFailure> {
    let facts = UpstreamFacts {
        headers: HeaderMap::new(),
        elapsed: Duration::ZERO,
        per_read_timeout: call.request.request.acompletion,
    };
    let transport = executor.transport(&mut call, &Arc::new(Mutex::new(Some(facts))));
    let provider = executor.route(call.deployment).text_provider();
    let begun = transport.begin(call.request.request, provider, &mut *call.logger)?;
    Ok(Box::pin(async move {
        let sent = transport.send(&begun, None).await?;
        tracked_stream(&begun, sent, &TracingCompletionLog)
    }))
}
