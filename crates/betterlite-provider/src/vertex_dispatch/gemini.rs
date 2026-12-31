use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_core::vertex_completion_dispatch::Resolution;
use betterlite_http::client_kind::ClientKind;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::chat::deployment::vertex::{
    VertexChatAnswer, VertexChatFailure, VertexChatRequest, VertexEntry, VertexRejection,
};
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_prompts::message_content::Message;
use betterlite_vertex::gemini_call::error::GeminiCallError;
use betterlite_vertex::gemini_call::{CallDeps, GeminiCall, GeminiReply, completion};
use betterlite_vertex::gemini_http::call::{Clients, SuppliedClient};
use betterlite_vertex::gemini_http::error::get_error_class;
use betterlite_vertex::gemini_http::error::{GeminiHttpError, GeminiStreamError};
use betterlite_vertex::gemini_http::post::{self, GeminiPost, OpenFuture, PostFuture, PostRequest};
use betterlite_vertex::gemini_request::error::RequestError;
use betterlite_vertex::gemini_response_parts::projection::CallMode;
use betterlite_vertex::gemini_stream::error::StreamError;
use betterlite_vertex::model_policy::capabilities::VertexCapabilityProvider;
use betterlite_vertex::model_policy::error::VertexAiError;
use betterlite_vertex::vertex_embedding_call::post::{ClientTimeout, PostError, Timeout};
use http::{HeaderMap, HeaderName, HeaderValue};
use jiff::Timestamp;
use secrecy::SecretString;
use uuid::Uuid;

use super::body;
use super::error::{envelope, warn_rejection};
use super::execution::{read_failure, rejected};
use super::frames;
use super::options::mapped_options;
use super::runtime::VertexChatRuntime;
use crate::prepared::body::headers::CallerHeaders as _;
use crate::studio_dispatch::MODEL_PREFIX;

// B1327's GeminiCall, given the composition's catalog, credentials, cache and counters
pub(crate) async fn dispatch<Fetch>(
    runtime: &VertexChatRuntime<Fetch>,
    request: &VertexChatRequest,
    resolution: &Resolution,
    client: &ProxiedClient,
    settings: &VertexDispatchSettings,
) -> Result<VertexChatAnswer, VertexChatFailure>
where
    Fetch: RemoteMediaFetcher + Sync,
{
    let messages: Vec<Message> =
        serde_json::from_value(serde_json::to_value(&request.request.messages)?)?;
    let non_default: Object =
        serde_json::from_value(serde_json::to_value(&resolution.optional_params)?)?;
    let (model, capability_provider) = studio_capability(&request.model, request.entry);
    let optional_params = mapped_options(&non_default, model, settings, runtime.catalog.as_ref())?;
    let mut litellm_params: Object =
        serde_json::from_value(serde_json::to_value(&resolution.litellm_params)?)?;
    litellm_params.insert(String::from("model"), Json::Text(model.to_owned()));
    let extra_headers = request.request.caller_headers()?.unwrap_or_default();
    let call = GeminiCall {
        provider: capability_provider,
        model,
        messages: &messages,
        optional_params: &optional_params,
        litellm_params: &litellm_params,
        api_base: resolution.api_base.as_deref(),
        gemini_api_key: resolution.api_key.as_ref(),
        project: resolution.project.as_deref(),
        location: resolution.location.as_deref(),
        credentials: resolution.credentials.as_ref(),
        extra_headers: &extra_headers,
        timeout: Some(request.timeout),
        acompletion: true,
        modify_params: false,
        now: Timestamp::now(),
        call_mode: call_mode(&non_default),
    };
    run_call(runtime, client, request, &call).await
}

// the deployment's own client answers the call, as LiteLLM hands its handler the client the deployment built
async fn run_call<Fetch>(
    runtime: &VertexChatRuntime<Fetch>,
    client: &ProxiedClient,
    request: &VertexChatRequest,
    call: &GeminiCall<'_>,
) -> Result<VertexChatAnswer, VertexChatFailure>
where
    Fetch: RemoteMediaFetcher + Sync,
{
    let entries = request.request.caller_entries()?;
    let supplied = entries
        .into_iter()
        .map(|(name, value)| (name, SecretString::from(value)))
        .collect();
    let clients = Clients {
        supplied: Some(supplied_client(client, request.timeout, supplied)),
        pooled: Arc::clone(&runtime.clients.pooled),
    };
    let deps = CallDeps {
        catalog: &runtime.catalog,
        llm: &runtime.llm,
        clients: &clients,
        capabilities: &runtime.capabilities,
        cache: client,
        fetcher: &runtime.fetcher,
        gcs: client,
        counter: &runtime.counter,
        hooks: &runtime.hooks,
        schema_template: None,
    };
    match Box::pin(completion(call, &deps, Box::new(Uuid::new_v4)))
        .await
        .map_err(failure)?
    {
        GeminiReply::Complete(response) => Ok(VertexChatAnswer::Complete {
            body: body::complete(&response)?,
            headers: HeaderMap::new(),
        }),
        GeminiReply::Stream(stream) => Ok(VertexChatAnswer::Stream {
            frames: frames::gemini(*stream),
            headers: HeaderMap::new(),
        }),
    }
}

// a deployment's own client answers with the deployment's deadline, not the handler's hundred-minute read timeout
pub(super) struct DeploymentTransport {
    client: ProxiedClient,
    timeout: Duration,
    supplied: Vec<(String, SecretString)>,
}

impl GeminiPost for DeploymentTransport {
    fn post<'request>(&'request self, request: PostRequest<'request>) -> PostFuture<'request> {
        let timed = with_deadline(request, self.timeout);
        Box::pin(post::buffered(&self.client, timed, &self.supplied))
    }

    // LiteLLM hands a streamed call no timeout at all, so the transport keeps its handler default there
    fn open<'request>(&'request self, request: PostRequest<'request>) -> OpenFuture<'request> {
        request.open_stream(&self.client, &self.supplied)
    }
}

// LiteLLM's `if timeout:` reads a zero timeout as absent, so only a real deployment timeout becomes the deadline
#[must_use]
pub(super) const fn with_deadline(request: PostRequest<'_>, timeout: Duration) -> PostRequest<'_> {
    match request.timeout {
        ClientTimeout::HandlerDefault if !timeout.is_zero() => PostRequest {
            timeout: ClientTimeout::Explicit(Timeout {
                total: timeout,
                connect: timeout,
            }),
            ..request
        },
        ClientTimeout::HandlerDefault | ClientTimeout::Explicit(_) => request,
    }
}

pub(super) fn supplied_client(
    client: &ProxiedClient,
    timeout: Duration,
    supplied: Vec<(String, SecretString)>,
) -> SuppliedClient {
    SuppliedClient {
        kind: ClientKind::Asynchronous,
        transport: Arc::new(DeploymentTransport {
            client: client.clone(),
            timeout,
            supplied,
        }),
    }
}

// the server marks a gemini/ deployment with that prefix, and LiteLLM's get_llm_provider strips it
pub(crate) fn studio_capability(
    model: &str,
    entry: VertexEntry,
) -> (&str, VertexCapabilityProvider) {
    match (model.strip_prefix(MODEL_PREFIX), entry) {
        (Some(name), VertexEntry::Normal | VertexEntry::Beta) => {
            (name, VertexCapabilityProvider::Gemini)
        }
        (None, VertexEntry::Normal) => (model, VertexCapabilityProvider::VertexAi),
        (None, VertexEntry::Beta) => (model, VertexCapabilityProvider::VertexAiBeta),
    }
}

// LiteLLM's is_function_call reads the legacy `functions` kwarg, which changes how parts map tool calls
fn call_mode(optional_params: &Object) -> CallMode {
    if optional_params.contains_key("functions") {
        return CallMode::LegacyFunction;
    }
    CallMode::Tools
}

// a cache request keeps LiteLLM's VertexAIError status, and a body failure answers the caller's own 400
pub(super) fn failure(error: GeminiCallError) -> VertexChatFailure {
    match error {
        GeminiCallError::Request(request) => request_failure(request),
        GeminiCallError::Http(http) => http_failure(http),
    }
}

fn request_failure(cause: RequestError) -> VertexChatFailure {
    match cause {
        RequestError::Cache(error) => rejected(error.status_code(), VertexRejection::Cache, &error),
        RequestError::Body(error) => rejected(400, VertexRejection::Body, &error),
        RequestError::Inline(error) => rejected(400, VertexRejection::InlineMedia, &error),
    }
}

pub(super) fn stream_failure(error: GeminiStreamError) -> VertexChatFailure {
    match error {
        GeminiStreamError::Http(http) => http_failure(http),
        GeminiStreamError::Timeout => VertexChatFailure::Timeout,
        GeminiStreamError::Body { source } => read_failure(source),
        GeminiStreamError::Chunk(StreamError::Embedded { status, message }) => {
            let vertex = get_error_class(message, status, &HeaderMap::new());
            provider_failure(&vertex)
        }
        other @ (GeminiStreamError::Line { .. }
        | GeminiStreamError::TooLarge { .. }
        | GeminiStreamError::Chunk(
            StreamError::Utf8 { .. }
            | StreamError::NotAnObject
            | StreamError::TooLarge { .. }
            | StreamError::Decode(_)
            | StreamError::Candidates(_)
            | StreamError::Usage(_)
            | StreamError::Close,
        )) => rejected(500, VertexRejection::Body, &other),
    }
}

fn http_failure(http: GeminiHttpError) -> VertexChatFailure {
    match http {
        GeminiHttpError::Credentials { source } => {
            warn_rejection(&source);
            VertexChatFailure::Rejected {
                status: 500,
                kind: VertexRejection::Credentials,
                message: source.to_string(),
            }
        }
        GeminiHttpError::Target { source } => {
            warn_rejection(&source);
            VertexChatFailure::Rejected {
                status: 400,
                kind: VertexRejection::Target,
                message: source.to_string(),
            }
        }
        GeminiHttpError::Flag { field } => {
            tracing::warn!(field, "the vertex dispatch rejected the call");
            VertexChatFailure::Rejected {
                status: 400,
                kind: VertexRejection::Flag,
                message: format!("the {field} value must be true or false"),
            }
        }
        GeminiHttpError::Encode { source } => VertexChatFailure::Encode { source },
        GeminiHttpError::Transport { source: post } => match post {
            PostError::Timeout => VertexChatFailure::Timeout,
            PostError::Send { source } => VertexChatFailure::Transport { source },
            refused @ (PostError::Url(_)
            | PostError::HeaderName { .. }
            | PostError::HeaderValue { .. }) => rejected(400, VertexRejection::Refused, &refused),
        },
        GeminiHttpError::Timeout(vertex) | GeminiHttpError::Provider(vertex) => {
            provider_failure(&vertex)
        }
    }
}

// LiteLLM raises VertexAIError, and the proxy renders its status, message and headers as the error body
pub(super) fn provider_failure(vertex: &VertexAiError) -> VertexChatFailure {
    VertexChatFailure::Provider {
        status: vertex.status_code,
        headers: Box::new(headers(vertex.headers.as_ref())),
        body: envelope(vertex.status_code, &vertex.message),
    }
}

fn headers(values: Option<&BTreeMap<String, String>>) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in values.into_iter().flatten() {
        let parsed = HeaderName::from_bytes(name.as_bytes())
            .ok()
            .zip(HeaderValue::from_str(value).ok());
        if let Some((field, text)) = parsed {
            map.insert(field, text);
        }
    }
    map
}
