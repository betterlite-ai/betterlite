use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{collections::HashSet, error::Error, fmt::Display, future::Future};
use tokio::time::timeout as with_timeout;

use super::{ChatDeployment, CompletionExecutor, TransportRequest, log::TracingCompletionLog};
use crate::text_completion_transport::{
    error::{TextCompletionError, TextCompletionFailure},
    stream::{StreamState, tracked_stream},
};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::{error::HttpError, proxy::ProxiedClient};
use futures_util::{StreamExt as _, future::BoxFuture, stream::try_unfold};
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Map, Value};
use url::Url;

use crate::speech::result::read_error_body;
use crate::text_completion_transport::sdk::{
    ClientConstructor, RawCompletion, SdkArguments, SdkError, TextCompletionSdk, status_error,
};
use betterlite_http::client_kind::ClientKind;
use betterlite_models::controls::multipart::{self, DEFAULT_MAX_RECURSE_DEPTH};

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const KEYWORDS: &str = "model prompt best_of echo frequency_penalty logit_bias logprobs max_tokens n presence_penalty seed stop stream stream_options suffix temperature top_p user extra_headers extra_query extra_body timeout";

// The provider answer the route needs besides the body it already got from the transport
#[derive(Debug, Clone, Default)]
pub struct UpstreamFacts {
    pub headers: HeaderMap,
    pub elapsed: Duration,
    pub disconnected: Option<Arc<AtomicBool>>,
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
        let seconds = arguments.timeout;
        let timeout = Duration::try_from_secs_f64(seconds).map_err(|_source| SdkError::Other {
            message: format!("the completion timeout {seconds} is not a duration"),
        })?;
        let base = arguments.base_url.as_deref().unwrap_or(DEFAULT_BASE_URL);
        Ok(Some(HttpCompletionSdk {
            client: self.client.clone(),
            kind,
            authorization,
            base_url: base.to_owned(),
            organization: arguments.organization.clone(),
            timeout,
            facts: Arc::clone(&self.facts),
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
}

struct Prepared {
    url: Url,
    headers: HeaderMap,
    body: Vec<u8>,
}

fn header_value(name: &str, value: &str) -> Result<HeaderValue, SdkError> {
    HeaderValue::try_from(value).map_err(|source| SdkError::Other {
        message: format!("the {name} header value is not valid: {source}"),
    })
}
impl HttpCompletionSdk {
    fn prepare(&self, data: &Map<String, Value>) -> Result<Prepared, SdkError> {
        let accepted = |key: &str| KEYWORDS.split_whitespace().any(|name| name == key);
        if let Some(name) = data.keys().find(|key| !accepted(key)) {
            let class = match self.kind {
                ClientKind::Asynchronous => "AsyncCompletions",
                ClientKind::Sync => "Completions",
            };
            return Err(SdkError::Other {
                message: format!("{class}.create() got an unexpected keyword argument '{name}'"),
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
        let mut url = Url::parse(&format!(
            "{}/completions",
            self.base_url.trim_end_matches('/')
        ))
        .map_err(|source| SdkError::Other {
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
        let fields = match extra {
            Some(Value::Object(fields)) => fields.into_iter().collect::<Vec<_>>(),
            Some(pairs @ Value::Array(_)) => serde_json::from_value(pairs).map_err(sdk_other)?,
            None | Some(Value::Bool(_) | Value::Null | Value::Number(_) | Value::String(_)) => {
                return Ok(headers);
            }
        };
        let mut overridden = HashSet::new();
        for (name, value) in fields {
            let text = value.as_str().ok_or_else(|| SdkError::Other {
                message: format!("the extra header {name} is not a string"),
            })?;
            let header_name =
                HeaderName::try_from(name.as_str()).map_err(|source| SdkError::Other {
                    message: format!("the extra header name {name} is not valid: {source}"),
                })?;
            if overridden.insert(header_name.clone()) {
                headers.remove(&header_name);
            }
            headers
                .try_append(header_name, header_value(&name, text)?)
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
        // the SDK's create(stream=True) hands back its chunk iterator instead of a buffered model
        let streamed = matches!(data.get("stream"), Some(Value::Bool(true)));
        let client = self.client.clone();
        let facts = Arc::clone(&self.facts);
        let deadline = self.timeout;
        async move {
            let Prepared { url, headers, body } = prepared?;
            let mut request = OutboundRequest {
                method: Method::POST,
                url,
                query: Vec::new(),
                headers,
                body: RequestBody::Json(body),
                deadline,
            };
            if streamed {
                let held = facts.lock().unwrap_or_else(PoisonError::into_inner).take();
                let signal = held.and_then(|state| state.disconnected);
                if signal.is_some() {
                    request.deadline = Duration::MAX;
                }
                return streamed_completion(&client, request, &facts, signal, deadline).await;
            }
            let started = Instant::now();
            let reply = client.send_buffered(request).await.map_err(sdk_other)?;
            record_facts(&facts, &reply.headers, started.elapsed());
            Ok(RawCompletion::Buffered {
                status: reply.status,
                headers: reply.headers,
                body: reply.body,
            })
        }
    }
}
// The SDK's chunk iterator: the response headers are recorded before the bytes stream in.
async fn streamed_completion(
    client: &ProxiedClient,
    request: OutboundRequest,
    facts: &Mutex<Option<UpstreamFacts>>,
    signal: Option<Arc<AtomicBool>>,
    limit: Duration,
) -> Result<RawCompletion, SdkError> {
    let started = Instant::now();
    let response = match with_timeout(limit, client.send(request)).await {
        Ok(Ok(response)) => response,
        Err(_) | Ok(Err(TransportError::Deadline(_) | TransportError::ConnectTimeout(_))) => {
            return Err(status_error(408, HeaderMap::new(), b"Request timed out."));
        }
        Ok(Err(error)) => return Err(sdk_other(error)),
    };
    let status = response.response.status().as_u16();
    let headers = response.response.headers().clone();
    record_facts(facts, &headers, started.elapsed());
    if status >= 400 {
        // the SDK reads a failed response before it raises, so its exception keeps the provider's error object
        let read = read_error_body(response.body_stream());
        let body = with_timeout(limit, read).await.map_err(sdk_other)?;
        return Err(status_error(status, headers, &body));
    }
    let body = try_unfold(response.body_stream(), move |mut input| {
        let disconnect = signal.clone();
        async move {
            let read = with_timeout(limit, input.next()).await.map_err(sdk_other)?;
            if let Some(Err(HttpError::Request(source))) = &read
                && let Some(flag) = disconnect
                && !source.is_timeout()
            {
                let mut causes = std::iter::successors(source.source(), |&cause| cause.source());
                let lost = causes.any(<dyn Error>::is::<hyper::Error>);
                flag.store(lost, Ordering::Relaxed);
            }
            let bytes = read.transpose().map_err(sdk_other)?;
            Ok(bytes.map(|chunk| (chunk, input)))
        }
    })
    .boxed();
    Ok(RawCompletion::Stream {
        status,
        headers,
        body,
    })
}
fn record_facts(facts: &Mutex<Option<UpstreamFacts>>, headers: &HeaderMap, elapsed: Duration) {
    *facts.lock().unwrap_or_else(PoisonError::into_inner) = Some(UpstreamFacts {
        headers: headers.clone(),
        elapsed,
        disconnected: None,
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
    deployment: &ChatDeployment,
    request: TransportRequest,
) -> Result<PendingStream, TextCompletionFailure> {
    let mut keyed = deployment.clone();
    keyed.api_key.clone_from(&request.api_key);
    let disconnected = request.acompletion.then(Arc::default);
    let mut facts = UpstreamFacts::default();
    facts.disconnected.clone_from(&disconnected);
    let transport = executor.transport(&keyed, &Arc::new(Mutex::new(Some(facts))));
    let provider = executor.route(deployment).text_provider();
    let begun = transport.begin(request, provider, &mut TracingCompletionLog)?;
    Ok(Box::pin(async move {
        let sent = transport.send(&begun, None).await?;
        tracked_stream(&begun, sent, &TracingCompletionLog, disconnected)
    }))
}
