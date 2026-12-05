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
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_prompts::message_content::Message;
use betterlite_vertex::gemini_call::error::GeminiCallError;
use betterlite_vertex::gemini_call::{CallDeps, GeminiCall, GeminiReply, completion};
use betterlite_vertex::gemini_http::call::{Clients, SuppliedClient};
use betterlite_vertex::gemini_http::error::{GeminiHttpError, GeminiStreamError};
use betterlite_vertex::gemini_http::post::{GeminiPost, OpenFuture, PostFuture, PostRequest};
use betterlite_vertex::gemini_request::error::RequestError;
use betterlite_vertex::gemini_response_parts::projection::CallMode;
use betterlite_vertex::model_policy::capabilities::VertexCapabilityProvider;
use betterlite_vertex::model_policy::error::VertexAiError;
use betterlite_vertex::vertex_embedding_call::post::{ClientTimeout, PostError, Timeout};
use http::{HeaderMap, HeaderName, HeaderValue};
use jiff::Timestamp;
use uuid::Uuid;

use super::body;
use super::error::{envelope, warn_rejection};
use super::execution::read_failure;
use super::frames;
use super::options::mapped_options;
use super::runtime::VertexChatRuntime;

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
    let optional_params = mapped_options(
        &non_default,
        &request.model,
        settings,
        runtime.catalog.as_ref(),
    )?;
    let litellm_params: Object =
        serde_json::from_value(serde_json::to_value(&resolution.litellm_params)?)?;
    let extra_headers = BTreeMap::new();
    let call = GeminiCall {
        provider: provider(request.entry),
        model: &request.model,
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
    // the deployment's own client answers this call, as LiteLLM hands its handler the client the deployment built
    let clients = Clients {
        supplied: Some(supplied_client(client, request.timeout)),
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
    match completion(&call, &deps, Box::new(Uuid::new_v4))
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
}

impl GeminiPost for DeploymentTransport {
    fn post<'request>(&'request self, request: PostRequest<'request>) -> PostFuture<'request> {
        self.client.post(with_deadline(request, self.timeout))
    }

    // LiteLLM hands a streamed call no timeout at all, so the transport keeps its handler default there
    fn open<'request>(&'request self, request: PostRequest<'request>) -> OpenFuture<'request> {
        self.client.open(request)
    }
}

// LiteLLM's `if timeout:` reads a zero timeout as absent, so only a real deployment timeout becomes the deadline
#[must_use]
pub(super) const fn with_deadline<'request>(
    request: PostRequest<'request>,
    timeout: Duration,
) -> PostRequest<'request> {
    match request.timeout {
        ClientTimeout::HandlerDefault if !timeout.is_zero() => PostRequest {
            url: request.url,
            headers: request.headers,
            body: request.body,
            timeout: ClientTimeout::Explicit(Timeout {
                total: timeout,
                connect: timeout,
            }),
        },
        ClientTimeout::HandlerDefault | ClientTimeout::Explicit(_) => request,
    }
}

pub(super) fn supplied_client(client: &ProxiedClient, timeout: Duration) -> SuppliedClient {
    SuppliedClient {
        kind: ClientKind::Asynchronous,
        transport: Arc::new(DeploymentTransport {
            client: client.clone(),
            timeout,
        }),
    }
}

const fn provider(entry: VertexEntry) -> VertexCapabilityProvider {
    match entry {
        VertexEntry::Normal => VertexCapabilityProvider::VertexAi,
        VertexEntry::Beta => VertexCapabilityProvider::VertexAiBeta,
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
        GeminiCallError::Request(RequestError::Cache(error)) => {
            warn_rejection(&error);
            VertexChatFailure::Rejected {
                status: error.status_code(),
                kind: VertexRejection::Cache,
                message: error.to_string(),
            }
        }
        GeminiCallError::Request(RequestError::Body(error)) => {
            warn_rejection(&error);
            VertexChatFailure::Rejected {
                status: 400,
                kind: VertexRejection::Body,
                message: error.to_string(),
            }
        }
        GeminiCallError::Request(RequestError::Inline(error)) => {
            warn_rejection(&error);
            VertexChatFailure::Rejected {
                status: 400,
                kind: VertexRejection::InlineMedia,
                message: error.to_string(),
            }
        }
        GeminiCallError::Http(http) => http_failure(http),
    }
}

// a frame's typed failure becomes the seam failure the relay logs, and a provider refusal keeps its status
pub(super) fn stream_failure(error: GeminiStreamError) -> VertexChatFailure {
    match error {
        GeminiStreamError::Http(http) => http_failure(http),
        GeminiStreamError::Timeout => VertexChatFailure::Timeout,
        GeminiStreamError::Body { source } => read_failure(source),
        other @ (GeminiStreamError::Line { .. }
        | GeminiStreamError::TooLarge { .. }
        | GeminiStreamError::Chunk(_)) => {
            warn_rejection(&other);
            VertexChatFailure::Rejected {
                status: 500,
                kind: VertexRejection::Body,
                message: other.to_string(),
            }
        }
    }
}

fn http_failure(http: GeminiHttpError) -> VertexChatFailure {
    if let Some(vertex) = http.provider() {
        return provider_failure(vertex);
    }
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
        GeminiHttpError::Transport { source } => post_failure(source),
        GeminiHttpError::Timeout(vertex) | GeminiHttpError::Provider(vertex) => {
            provider_failure(&vertex)
        }
    }
}

fn post_failure(source: PostError) -> VertexChatFailure {
    match source {
        PostError::Timeout => VertexChatFailure::Timeout,
        PostError::Send { source } => VertexChatFailure::Transport { source },
        refused @ (PostError::Url(_)
        | PostError::HeaderName { .. }
        | PostError::HeaderValue { .. }) => {
            warn_rejection(&refused);
            VertexChatFailure::Rejected {
                status: 400,
                kind: VertexRejection::Refused,
                message: refused.to_string(),
            }
        }
    }
}

// LiteLLM raises VertexAIError, and the proxy renders its status, message and headers as the error body
pub(super) fn provider_failure(vertex: &VertexAiError) -> VertexChatFailure {
    VertexChatFailure::Provider {
        status: vertex.status_code,
        headers: headers(vertex.headers.as_ref()),
        body: envelope(vertex.status_code, &vertex.message),
    }
}

fn headers(values: Option<&BTreeMap<String, String>>) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in values.into_iter().flatten() {
        let parsed = HeaderName::from_bytes(name.as_bytes())
            .ok()
            .zip(HeaderValue::from_str(value).ok());
        if let Some((name, value)) = parsed {
            map.insert(name, value);
        }
    }
    map
}
