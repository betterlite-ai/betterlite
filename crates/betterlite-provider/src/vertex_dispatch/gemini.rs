use std::collections::BTreeMap;

use betterlite_core::vertex_completion_dispatch::Resolution;
use betterlite_openai::chat::deployment::vertex::{
    VertexChatAnswer, VertexChatFailure, VertexChatRequest, VertexEntry,
};
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_prompts::message_content::Message;
use betterlite_vertex::gemini_call::error::GeminiCallError;
use betterlite_vertex::gemini_call::{CallDeps, GeminiCall, GeminiReply, completion};
use betterlite_vertex::gemini_http::error::GeminiHttpError;
use betterlite_vertex::gemini_request::error::RequestError;
use betterlite_vertex::gemini_response_parts::projection::CallMode;
use betterlite_vertex::model_policy::capabilities::VertexCapabilityProvider;
use betterlite_vertex::model_policy::error::VertexAiError;
use betterlite_vertex::vertex_embedding_call::post::PostError;
use http::{HeaderMap, HeaderName, HeaderValue};
use jiff::Timestamp;
use uuid::Uuid;

use super::body;
use super::error::envelope;
use super::frames;
use super::runtime::VertexChatRuntime;

// B1327's GeminiCall, given the composition's catalog, credentials, cache and counters
pub(crate) async fn dispatch<Fetch>(
    runtime: &VertexChatRuntime<Fetch>,
    request: &VertexChatRequest,
    resolution: &Resolution,
) -> Result<VertexChatAnswer, VertexChatFailure>
where
    Fetch: RemoteMediaFetcher + Sync,
{
    let messages: Vec<Message> =
        serde_json::from_value(serde_json::to_value(&request.request.messages)?)?;
    let optional_params: Object =
        serde_json::from_value(serde_json::to_value(&resolution.optional_params)?)?;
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
        call_mode: call_mode(&optional_params),
    };
    let deps = CallDeps {
        catalog: &runtime.catalog,
        llm: &runtime.llm,
        clients: &runtime.clients,
        capabilities: &runtime.capabilities,
        cache: &runtime.transport,
        fetcher: &runtime.fetcher,
        gcs: &runtime.transport,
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

const fn provider(entry: VertexEntry) -> VertexCapabilityProvider {
    match entry {
        VertexEntry::Normal => VertexCapabilityProvider::VertexAi,
        VertexEntry::Beta => VertexCapabilityProvider::VertexAiBeta,
    }
}

// LiteLLM's is_function_call reads the legacy `functions` kwarg, which changes how parts map tool calls
fn call_mode(optional_params: &betterlite_prompts::arguments::json::Object) -> CallMode {
    if optional_params.contains_key("functions") {
        return CallMode::LegacyFunction;
    }
    CallMode::Tools
}

pub(super) fn failure(error: GeminiCallError) -> VertexChatFailure {
    match error {
        GeminiCallError::Request(source) => request_failure(source),
        GeminiCallError::Http(http) => http_failure(http),
    }
}

// a cache request keeps LiteLLM's VertexAIError status, and a body failure answers the caller's own 400
fn request_failure(source: RequestError) -> VertexChatFailure {
    match source {
        RequestError::Cache(error) => VertexChatFailure::Request {
            status: error.status_code(),
            message: error.to_string(),
        },
        message @ (RequestError::Body(_) | RequestError::Inline(_)) => VertexChatFailure::Request {
            status: 400,
            message: message.to_string(),
        },
    }
}

fn http_failure(http: GeminiHttpError) -> VertexChatFailure {
    if let Some(vertex) = http.provider() {
        return provider_failure(vertex);
    }
    match http {
        GeminiHttpError::Credentials { source } => VertexChatFailure::Request {
            status: 500,
            message: source.to_string(),
        },
        GeminiHttpError::Target { source } => VertexChatFailure::Request {
            status: 400,
            message: source.to_string(),
        },
        GeminiHttpError::Flag { field } => VertexChatFailure::Request {
            status: 400,
            message: format!("the {field} value must be true or false"),
        },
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
        | PostError::HeaderValue { .. }) => VertexChatFailure::Request {
            status: 400,
            message: refused.to_string(),
        },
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
