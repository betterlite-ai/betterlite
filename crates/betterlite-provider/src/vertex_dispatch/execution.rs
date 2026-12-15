#[rustfmt::skip] use async_trait::async_trait;
#[rustfmt::skip] use std::{error::Error as StdError, future::Future, pin::Pin, sync::Arc, time::Duration};
#[rustfmt::skip] use betterlite_config::sections::vertex_credential_sources::{VertexSettings, credential_source::ConfiguredCredentials};
#[rustfmt::skip] use betterlite_config::vertex::VertexDispatchSettings;
#[rustfmt::skip] use betterlite_core::vertex_completion_dispatch::Resolution;
#[rustfmt::skip] use betterlite_http::{client_kind::ClientKind, error::HttpError, proxy::{limits::TransportLimits, outbound::{OutboundRequest, RequestBody}, transport_error::TransportError}};
#[rustfmt::skip] use betterlite_models::{call_helpers::finish_reason::map_finish_reason, catalog::ModelCatalog, provider_model_sets::{ProviderModelSet, ProviderModelSets}, usage_sum::Usage, utf8_text::decode_replacing_invalid};
#[rustfmt::skip] use betterlite_openai::chat::deployment::vertex::{VertexChatAnswer, VertexChatFailure, VertexChatRequest, VertexFrameFailure, VertexRejection};
#[rustfmt::skip] use betterlite_openai::openai_base_config::Headers;
#[rustfmt::skip] use betterlite_prompts::{arguments::json::Object, message_content::Message};
#[rustfmt::skip] use betterlite_tokenizer::count::{Counter, error::CountError, request::{Message as CountMessage, TextInput, TokenRequest}};
#[rustfmt::skip] use betterlite_tokenizer::engine::{Engine, assets::bundled, error::EngineError, tiktoken::{Encoding, TiktokenEngine}};
#[rustfmt::skip] use betterlite_vertex::{credential_sources::getters::VertexParams, gemini_options::defaults::GenerationDefaults};
#[rustfmt::skip] use betterlite_vertex::legacy_prediction::{client::PredictionClient, projection::{LegacyMessage, LegacyResult, LegacyUsage, ProjectionServices}, records::LegacyChunk};
#[rustfmt::skip] use betterlite_vertex::legacy_vertex::{LegacyCompletion, LegacyDeps, LegacyRequest, cache::NoClientCache, complete, error::LegacyVertexError, fake_response};
#[rustfmt::skip] use betterlite_vertex::token_cache::{error::CredentialCacheError, probe::AccessToken};
#[rustfmt::skip] use betterlite_vertex::token_refresh::CredentialRefresh;
#[rustfmt::skip] use betterlite_vertex::vertex_agent_engine::{auth::{AgentAuth, auth_headers}, error::{AgentEngineError, get_error_class}, records::{AgentEngineTarget, TokenCounter, complete_url, transform_request, transform_response}};
#[rustfmt::skip] use futures_util::{Stream, StreamExt as _, stream};
#[rustfmt::skip] use http::{HeaderMap, HeaderName, HeaderValue, Method};
#[rustfmt::skip] use jiff::Timestamp;
#[rustfmt::skip] use thiserror::Error;
#[rustfmt::skip] use url::Url;
#[rustfmt::skip] use uuid::Uuid;
#[rustfmt::skip] use crate::adapters::vertex_agent_stream::{StreamDeps, StreamLogger, StreamPostCall, StreamRequest, UuidV4, VertexAgentStreamError, open, transport::{StreamHead, StreamTransport}};
#[rustfmt::skip] use super::{error::{envelope, warn_rejection}, frames, options::mapped_options, runtime::VertexChatRuntime};
#[rustfmt::skip] use crate::prepared::body::headers::is_credential_header;

// B1320's legacy binder counts with the cl100k encoding, which the retired SDK's tokenizer always used.
#[rustfmt::skip] pub struct LegacyState { pub sets: ProviderModelSets, pub encoding: Engine }
#[rustfmt::skip] impl LegacyState {
    pub fn new(catalog: &ModelCatalog) -> Result<Self, LegacyEncodingError> {
        let mut sets = ProviderModelSets::default();
        sets.add_known_models(catalog);
        Ok(Self { sets, encoding: cl100k_engine()? })
    }
}
#[derive(Debug, Error)]
#[rustfmt::skip] pub enum LegacyEncodingError {
    #[error("the bundled cl100k vocabulary is missing")]
    Vocabulary,
    #[error(transparent)] Engine(#[from] EngineError),
}
#[rustfmt::skip] fn cl100k_engine() -> Result<Engine, LegacyEncodingError> {
    let encoding = Encoding::Cl100kBase;
    let vocabulary = bundled(encoding).ok_or(LegacyEncodingError::Vocabulary)?;
    let engine = TiktokenEngine::from_bpe_file(encoding, &vocabulary)?;
    Ok(Engine::Tiktoken(Arc::new(engine)))
}

// The binder offers its lookup the resolved values by reference, so the future owns copies and borrows only the refresh state.
#[rustfmt::skip] fn access_lookup<'refresh>(refresh: &'refresh CredentialRefresh, credentials: Option<ConfiguredCredentials>, project: Option<String>) -> Pin<Box<dyn Future<Output = Result<AccessToken, CredentialCacheError>> + Send + 'refresh>> {
    Box::pin(async move {
        refresh.get_access_token_async(credentials.as_ref(), project.as_deref()).await
    })
}

// LiteLLM's Agent Engine base handler posts the last message to :streamQuery and folds a buffered SSE answer; the deployment's client reaches the adapter through the seam the request tests drive.
#[rustfmt::skip] pub(super) async fn agent_with<Fetch>(runtime: &VertexChatRuntime<Fetch>, request: &VertexChatRequest, resolution: &Resolution, transport: Arc<dyn StreamTransport>) -> Result<VertexChatAnswer, VertexChatFailure> where Fetch: Send + Sync {
    let messages: Vec<Message> = serde_json::from_value(serde_json::to_value(&request.request.messages)?)?;
    let vertex = VertexSettings::default();
    let params = VertexParams { project: resolution.project.as_deref(), ai_project: None, location: resolution.location.as_deref(), ai_location: None, credentials: resolution.credentials.as_ref(), ai_credentials: None };
    let auth = AgentAuth { params, vertex: &vertex };
    let mut caller = request.request.supplied_headers()?.unwrap_or_default();
    caller.retain(|name, _| !name.eq_ignore_ascii_case("authorization") && !name.eq_ignore_ascii_case("content-type"));
    let defaults = Box::pin(auth_headers(&auth, &Headers::new(), |credentials, project| access_lookup(runtime.llm.refresh.as_ref(), credentials.cloned(), project.map(str::to_owned)))).await.map_err(|source| rejected(500, VertexRejection::Credentials, &source))?;
    let mapped = append_agent_headers(&defaults, &caller)?;
    let target = AgentEngineTarget { model: &request.model, project: resolution.project.as_deref(), location: resolution.location.as_deref() };
    let url = complete_url(&target).map_err(|source| agent_failure(&source))?;
    let payload = transform_request(&messages, &resolution.optional_params, Uuid::new_v4()).map_err(|source| agent_failure(&source))?;
    let wait = request_deadline(request.timeout);
    if request.request.stream {
        let logger = NoLogger;
        let transport_at_deadline: Arc<dyn StreamTransport> = Arc::new(DeadlineTransport { inner: transport, deadline: wait });
        let deps = StreamDeps { supplied: None, default_client: transport_at_deadline, ids: Arc::new(UuidV4), logger: &logger };
        let stream = Box::pin(open(&StreamRequest { model: &request.model, provider: "vertex_ai", url: &url, headers: mapped, data: &payload, messages: &messages, kind: ClientKind::Asynchronous }, &deps)).await.map_err(stream_failure)?;
        return Ok(VertexChatAnswer::Stream { frames: frames::agent(stream), headers: HeaderMap::new() });
    }
    let payload_body = serde_json::to_vec(&payload)?;
    let target_url = Url::parse(&url).map_err(|source| rejected(400, VertexRejection::Target, &source))?;
    let head = transport.post(OutboundRequest { method: Method::POST, url: target_url, query: Vec::new(), headers: mapped, body: RequestBody::Json(payload_body), deadline: wait }).await.map_err(|source| VertexChatFailure::Transport { source })?;
    let (status, response_body) = read_body(head).await?;
    if status >= 400 {
        return Err(agent_failure(&get_error_class(&decode_replacing_invalid(&response_body), status)));
    }
    let counter = RuntimeTokenCounter { counter: runtime.counter.as_ref() };
    let answer = Box::pin(transform_response(status, &response_body, &request.model, &messages, &counter)).await.map_err(|source| agent_failure(&source))?;
    let result = LegacyResult { message: LegacyMessage::Content(answer.content), created: u64::try_from(Timestamp::now().as_second()).unwrap_or(0), model: answer.model, usage: legacy_usage(answer.usage.as_ref()), finish_reason: None };
    let body = serde_json::to_vec(&fake_response::model_response(&result, content_of(&result.message), Uuid::new_v4))?;
    Ok(VertexChatAnswer::Complete { body, headers: HeaderMap::new() })
}

#[rustfmt::skip]
fn append_agent_headers(defaults: &Headers, caller: &Headers) -> Result<HeaderMap, VertexChatFailure> {
    let mut mapped = HeaderMap::new();
    for (name, text) in defaults.iter().chain(caller) {
        let name = HeaderName::try_from(name.as_str()).map_err(|source| rejected(400, VertexRejection::Refused, &source))?;
        let mut value = HeaderValue::try_from(text.as_str()).map_err(|source| rejected(400, VertexRejection::Refused, &source))?;
        if is_credential_header(name.as_str()) {
            value.set_sensitive(true);
        }
        mapped.try_append(name, value).map_err(|source| rejected(400, VertexRejection::Refused, &source))?;
    }
    Ok(mapped)
}
// LiteLLM hands the Agent Engine handler the completion's timeout, so the deployment deadline replaces the adapter's default read one.
#[rustfmt::skip] pub(super) struct DeadlineTransport { pub(super) inner: Arc<dyn StreamTransport>, pub(super) deadline: Duration }
#[async_trait]
#[rustfmt::skip] impl StreamTransport for DeadlineTransport {
    fn kind(&self) -> ClientKind { self.inner.kind() }
    async fn post(&self, mut request: OutboundRequest) -> Result<StreamHead, TransportError> { request.deadline = self.deadline; self.inner.post(request).await }
}
// the 16 MiB cap betterlite-http puts on a buffered response; this seam hands the body out as chunks instead
pub(super) const MAX_RESPONSE_BYTES: usize = 0x0100_0000;
pub(super) async fn read_body(mut head: StreamHead) -> Result<(u16, Vec<u8>), VertexChatFailure> {
    let status = head.status;
    let mut body = Vec::new();
    while let Some(item) = head.chunks.next().await {
        let chunk = item.map_err(read_failure)?;
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(VertexChatFailure::Transport {
                source: TransportError::BodyTooLarge {
                    limit: MAX_RESPONSE_BYTES,
                },
            });
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, body))
}
// LiteLLM maps these six publisher sets with VertexGeminiConfig before the non-Gemini handler builds its predict call.
#[rustfmt::skip] const PUBLISHER_SETS: [ProviderModelSet; 6] = [ProviderModelSet::VertexChat, ProviderModelSet::VertexCodeChat, ProviderModelSet::VertexText, ProviderModelSet::VertexCodeText, ProviderModelSet::VertexLanguage, ProviderModelSet::VertexVision];

// LiteLLM's non-Gemini completion: B1320's selection, projection and prediction binders answer the request through the seam the request tests drive.
#[rustfmt::skip] pub(super) async fn legacy_with<Fetch, Client>(runtime: &VertexChatRuntime<Fetch>, request: &VertexChatRequest, resolution: &Resolution, prediction: &Client, settings: &VertexDispatchSettings) -> Result<VertexChatAnswer, VertexChatFailure>
where Client: PredictionClient, Fetch: Send + Sync {
    let given: Object = serde_json::from_value(serde_json::to_value(&resolution.optional_params)?)?;
    #[rustfmt::skip]
    let publisher = PUBLISHER_SETS.into_iter().any(|set| runtime.legacy.sets.sets.get(&set).is_some_and(|models| models.contains(&request.model)));
    let options = if publisher { mapped_options(&given, &request.model, settings, runtime.catalog.as_ref())? } else { given };
    let services = ProjectionServices { now: u64::try_from(Timestamp::now().as_second()).unwrap_or(0), encoding: &runtime.legacy.encoding, finish_reason: map_finish_reason };
    let defaults = GenerationDefaults::default();
    let deps = LegacyDeps { sets: &runtime.legacy.sets, defaults: &defaults, services: &services, identifier: Uuid::new_v4, credentials: resolution.credentials.as_ref(), project: resolution.project.as_deref(), location: resolution.location.as_deref() };
    let call = LegacyRequest { model: &request.model, messages: &request.request.messages, options, acompletion: !resolution.legacy_stream };
    let completion = Box::pin(complete(&NoClientCache::<Client>::default(), prediction, call, deps, |credentials, project| access_lookup(runtime.llm.refresh.as_ref(), credentials.cloned(), project.map(str::to_owned)))).await.map_err(|error| legacy_failure(&error))?;
    answer(completion, &request.model)
}
// The binder answers with a ModelResponse, a text stream or the code model's one-shot fake stream.
#[rustfmt::skip] fn answer(completion: LegacyCompletion, model: &str) -> Result<VertexChatAnswer, VertexChatFailure> {
    match completion {
        LegacyCompletion::Response(result) => Ok(VertexChatAnswer::Complete { body: serde_json::to_vec(&fake_response::model_response(&result, content_of(&result.message), Uuid::new_v4))?, headers: HeaderMap::new() }),
        LegacyCompletion::Chunks(source) => Ok(VertexChatAnswer::Stream { frames: frames::legacy(texts(source, LegacyVertexError::Delegated), model), headers: HeaderMap::new() }),
        LegacyCompletion::Prediction(source) => Ok(VertexChatAnswer::Stream { frames: frames::legacy(texts(source, LegacyVertexError::Prediction), model), headers: HeaderMap::new() }),
        LegacyCompletion::Words(source) => Ok(VertexChatAnswer::Stream { frames: frames::legacy(stream::iter(source).map(Ok::<String, VertexFrameFailure>), model), headers: HeaderMap::new() }),
        LegacyCompletion::FakeStream(source) => Ok(VertexChatAnswer::Stream { frames: frames::fake(source, model), headers: HeaderMap::new() }),
    }
}
#[rustfmt::skip] const fn content_of(message: &LegacyMessage) -> Option<&str> {
    match message {
        LegacyMessage::Content(text) => Some(text.as_str()),
        LegacyMessage::Copied(_) | LegacyMessage::Unchanged => None,
    }
}
// a legacy stream chunk is the text CustomStreamWrapper reads as the delta content, and its typed failure becomes the seam's
#[rustfmt::skip] fn texts<S, E>(source: S, wrap: fn(E) -> LegacyVertexError) -> impl Stream<Item = Result<String, VertexFrameFailure>> + Send + Unpin + 'static
where
    S: Stream<Item = Result<LegacyChunk, E>> + Send + Unpin + 'static, E: 'static,
{
    source.map(move |item| match item {
        Ok(chunk) => Ok(chunk.text),
        Err(error) => Err(legacy_failure(&wrap(error))),
    })
}
#[rustfmt::skip] pub(super) const fn request_deadline(timeout: Duration) -> Duration {
    if timeout.is_zero() { TransportLimits::DEFAULT.read_timeout } else { timeout }
}
#[rustfmt::skip] const fn legacy_usage(usage: Option<&Usage>) -> LegacyUsage {
    let Some(found) = usage else {
        return LegacyUsage { prompt_tokens: 0, completion_tokens: 0, total_tokens: 0 };
    };
    LegacyUsage { prompt_tokens: found.prompt_tokens, completion_tokens: found.completion_tokens, total_tokens: found.total_tokens }
}
#[rustfmt::skip] pub(super) fn read_failure(source: HttpError) -> VertexChatFailure {
    match source {
        HttpError::Timeout => VertexChatFailure::Timeout,
        refused @ (HttpError::Required { .. } | HttpError::DotSegment { .. } | HttpError::UnsupportedProxyScheme { .. } | HttpError::InvalidProxyUrl { .. } | HttpError::Client(_) | HttpError::Request(_) | HttpError::TooLarge { .. }) => VertexChatFailure::Transport { source: TransportError::Rejected(refused) },
    }
}
#[rustfmt::skip] pub(super) fn rejected(status: u16, kind: VertexRejection, error: &(dyn StdError + 'static)) -> VertexChatFailure {
    warn_rejection(error);
    VertexChatFailure::Rejected { status, kind, message: error.to_string() }
}

#[rustfmt::skip] fn agent_failure(error: &AgentEngineError) -> VertexChatFailure {
    match error {
        AgentEngineError::Api { status_code, message } => VertexChatFailure::Provider { status: *status_code, headers: Box::new(HeaderMap::new()), body: envelope(*status_code, message) },
        AgentEngineError::Auth(source) => rejected(500, VertexRejection::Credentials, source),
        AgentEngineError::ProjectRequired | AgentEngineError::EmptyMessages | AgentEngineError::FieldType { .. } | AgentEngineError::Location(_) | AgentEngineError::NotUtf8(_, _) => rejected(error.status_code().unwrap_or(500), VertexRejection::Body, error),
    }
}

#[rustfmt::skip] pub(super) fn stream_failure(error: VertexAgentStreamError) -> VertexChatFailure {
    match error {
        VertexAgentStreamError::Provider(source) => agent_failure(&source),
        VertexAgentStreamError::Transport { source } => VertexChatFailure::Transport { source },
        VertexAgentStreamError::Body { source } => read_failure(source),
        VertexAgentStreamError::Timeout => VertexChatFailure::Timeout,
        VertexAgentStreamError::Encode { source } => VertexChatFailure::Encode { source },
        refused @ (VertexAgentStreamError::Chunk(_) | VertexAgentStreamError::ChunkNotObject | VertexAgentStreamError::Line(_) | VertexAgentStreamError::TooLarge { .. } | VertexAgentStreamError::Url { .. }) => rejected(500, VertexRejection::Body, &refused),
    }
}

#[rustfmt::skip] fn legacy_failure(error: &LegacyVertexError) -> VertexChatFailure {
    match error {
        LegacyVertexError::Cache(_) | LegacyVertexError::Credentials(_) => rejected(error.status(), VertexRejection::Credentials, error),
        LegacyVertexError::Defaults(_) | LegacyVertexError::SafetyNotList | LegacyVertexError::SafetyItemNotMapping | LegacyVertexError::MissingModelId | LegacyVertexError::CustomEndpointContext | LegacyVertexError::Prediction(_) | LegacyVertexError::Delegated(_) | LegacyVertexError::Stream(_) => rejected(error.status(), VertexRejection::Body, error),
    }
}

// LiteLLM's agent transformation counts with token_counter: messages add the reply priming, the answer text does not.
#[rustfmt::skip] struct RuntimeTokenCounter<'runtime> { counter: &'runtime Counter }

#[rustfmt::skip] impl TokenCounter for RuntimeTokenCounter<'_> {
    async fn count_messages(&self, model: &str, messages: &[Message]) -> Result<u64, CountError> {
        let counted_messages: Vec<CountMessage> = serde_json::from_value(serde_json::to_value(messages).map_err(|source| CountError::Json { source })?).map_err(|source| CountError::Json { source })?;
        let request = TokenRequest { model, custom_tokenizer: None, text: None, messages: Some(counted_messages.as_slice()), count_response_tokens: Some(false), tools: None, tool_choice: None };
        let counted = self.counter.count(&request).await?;
        u64::try_from(counted).map_err(|_overflow| CountError::Overflow)
    }
    async fn count_response_tokens(&self, model: &str, text: &str) -> Result<u64, CountError> {
        let input = TextInput::One(text.to_owned());
        let request = TokenRequest { model, custom_tokenizer: None, text: Some(&input), messages: None, count_response_tokens: Some(true), tools: None, tool_choice: None };
        let counted = self.counter.count(&request).await?;
        u64::try_from(counted).map_err(|_overflow| CountError::Overflow)
    }
}

// the proxy's logging hooks already record the call, so the adapter's own post-call record is a no-op
#[rustfmt::skip] struct NoLogger;

#[rustfmt::skip] impl StreamLogger for NoLogger {
    fn post_call(&self, _call: StreamPostCall<'_>) {}
}
