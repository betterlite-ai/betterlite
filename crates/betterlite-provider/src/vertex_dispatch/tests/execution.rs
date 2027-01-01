#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::str::from_utf8;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_core::vertex_completion_dispatch::{Entry, Resolution, Route};
use betterlite_http::client_kind::ClientKind;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::{Extra, Json};
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::vertex::{
    VertexChatAnswer, VertexChatFailure, VertexChatRequest, VertexEntry, VertexFrameFailure,
    VertexFrameStream,
};
use betterlite_openai::chat_content::RefuseDownloads;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_streaming::collected_assembly::silent::silent_hooks;
use betterlite_tokenizer::count::runtime::runtime_counter;
use betterlite_vertex::credential_sources::sdk::SystemClock;
use betterlite_vertex::gemini_http::call::{Clients, VertexLlm};
use betterlite_vertex::gemini_http::post::GeminiPost;
use betterlite_vertex::legacy_prediction::client::{
    EndpointPredictRequest, PredictionClient, PredictionStream, PublisherPredictRequest,
    chat_streaming_body,
};
use betterlite_vertex::legacy_prediction::error::PredictionError;
use betterlite_vertex::legacy_prediction::records::{
    LegacyChunk, PredictionsReply, ReplyMeta, TextReply, UsageMetadata,
};
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::executor::CredentialExecutor;
use betterlite_vertex::token_refresh::CredentialRefresh;
use futures_util::{StreamExt as _, stream};
use http::header::AUTHORIZATION;
use http::{HeaderMap, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::Number;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::task::TaskTracker;

use crate::adapters::vertex_agent_stream::transport::{StreamHead, StreamTransport};
use crate::vertex_dispatch::execution::{
    DeadlineTransport, LegacyState, MAX_RESPONSE_BYTES, agent_with, legacy_with, read_body,
};
use crate::vertex_dispatch::runtime::{CatalogLookup, VertexChatRuntime};
use crate::vertex_partner_dispatch::ProductionHandlers;

use super::{CountingExecutor, client, model_catalog};

// the model sets B1320's selection reads: a text model, a code text model and a chat model, all Vertex's own
const CATALOG: &str = r#"{
    "text-bison": {"litellm_provider": "vertex_ai-text-models"},
    "code-bison": {"litellm_provider": "vertex_ai-code-text-models"},
    "chat-bison": {"litellm_provider": "vertex_ai-chat-models"}
}"#;

// one chunk of a legacy answer, and the stop the wrapper adds after it
#[derive(Deserialize)]
struct Frame {
    choices: Vec<FrameChoice>,
}

#[derive(Deserialize)]
struct FrameChoice {
    delta: Fields,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Fields {
    role: Option<String>,
    content: Option<String>,
}

// the ModelResponse a buffered legacy answer writes
#[derive(Deserialize)]
struct Completed {
    choices: Vec<CompletedChoice>,
    usage: CompletedUsage,
}

#[derive(Deserialize)]
struct CompletedUsage {
    #[serde(rename = "completion_tokens")]
    completion: i64,
    #[serde(rename = "prompt_tokens")]
    prompt: i64,
    #[serde(rename = "total_tokens")]
    total: i64,
}

#[derive(Deserialize)]
struct CompletedChoice {
    message: Fields,
}

// what the fake transport saw beside the body, which the request owns and drops
#[derive(Clone)]
struct Sent {
    authorization: Option<String>,
    headers: HeaderMap,
    url: String,
    deadline: Duration,
}

// clippy's type_complexity threshold rejects the chunk queue spelled out in the struct
type Chunks = Mutex<Option<Vec<Result<Vec<u8>, HttpError>>>>;

struct FakeTransport {
    status: u16,
    chunks: Chunks,
    seen: Mutex<Vec<Sent>>,
}

impl FakeTransport {
    fn new(status: u16, chunks: Vec<Result<Vec<u8>, HttpError>>) -> Self {
        let stored = Mutex::new(Some(chunks));
        let seen = Mutex::new(Vec::new());
        Self {
            status,
            chunks: stored,
            seen,
        }
    }

    fn seen(&self) -> Vec<Sent> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl StreamTransport for FakeTransport {
    fn kind(&self) -> ClientKind {
        ClientKind::Asynchronous
    }

    async fn post(&self, request: OutboundRequest) -> Result<StreamHead, TransportError> {
        let authorization = request
            .headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Sent {
                authorization,
                headers: request.headers,
                url: request.url.to_string(),
                deadline: request.deadline,
            });
        let chunks = self
            .chunks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap_or_default();
        Ok(StreamHead {
            status: self.status,
            chunks: stream::iter(chunks).boxed(),
        })
    }
}

// the prediction RPCs the legacy binder calls, with one text and one chunk stream to answer them
struct FakePredictions {
    text: String,
    chunks: Vec<LegacyChunk>,
    meta: ReplyMeta,
    seen: Mutex<Vec<PublisherPredictRequest>>,
    endpoints: Mutex<Vec<EndpointPredictRequest>>,
}

impl FakePredictions {
    fn new(text: &str) -> Self {
        let reply = text.to_owned();
        let chunks = vec![LegacyChunk {
            text: reply.clone(),
        }];
        let seen = Mutex::new(Vec::new());
        let meta = ReplyMeta {
            candidates: None,
            usage_metadata: Some(UsageMetadata {
                prompt_token_count: Some(7),
                candidates_token_count: Some(5),
                total_token_count: Some(12),
            }),
        };
        Self {
            text: reply,
            chunks,
            meta,
            seen,
            endpoints: Mutex::new(Vec::new()),
        }
    }

    fn record(&self, request: &PublisherPredictRequest) {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.clone());
    }

    fn seen(&self) -> Vec<PublisherPredictRequest> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn endpoints(&self) -> Vec<EndpointPredictRequest> {
        self.endpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn chunk_stream(&self) -> PredictionStream {
        let mut chunks: Vec<Result<LegacyChunk, PredictionError>> = Vec::new();
        for chunk in &self.chunks {
            chunks.push(Ok(chunk.clone()));
        }
        stream::iter(chunks).boxed()
    }
}

impl PredictionClient for FakePredictions {
    fn send_message_async(
        &self,
        request: &PublisherPredictRequest,
    ) -> impl Future<Output = Result<TextReply, PredictionError>> + Send {
        self.record(request);
        ready(Ok(TextReply {
            text: self.text.clone(),
            meta: self.meta.clone(),
        }))
    }

    fn predict_async(
        &self,
        request: &PublisherPredictRequest,
    ) -> impl Future<Output = Result<TextReply, PredictionError>> + Send {
        self.send_message_async(request)
    }

    // the endpoint RPC answers an empty prediction list
    #[rustfmt::skip]
    fn predict_endpoint(&self, request: &EndpointPredictRequest) -> impl Future<Output = Result<PredictionsReply, PredictionError>> + Send {
        self.endpoints.lock().unwrap_or_else(PoisonError::into_inner).push(request.clone());
        ready(Ok(PredictionsReply { predictions: Vec::new(), meta: ReplyMeta::default() }))
    }

    fn send_message_streaming_async(
        &self,
        request: &PublisherPredictRequest,
    ) -> impl Future<Output = Result<PredictionStream, PredictionError>> + Send {
        self.record(request);
        ready(Ok(self.chunk_stream()))
    }

    fn predict_streaming_async(
        &self,
        request: &PublisherPredictRequest,
    ) -> impl Future<Output = Result<PredictionStream, PredictionError>> + Send {
        self.record(request);
        ready(Ok(self.chunk_stream()))
    }
}

// the runtime the server installs, over the same fake credential executor the cache test uses
pub(super) fn composed() -> VertexChatRuntime<RefuseDownloads> {
    let catalog = model_catalog(CATALOG);
    let transport_client: Arc<ProxiedClient> = Arc::new(client());
    let pooled_client: Arc<ProxiedClient> = Arc::clone(&transport_client);
    let pooled: Arc<dyn GeminiPost> = pooled_client;
    let executor: Arc<dyn CredentialExecutor> = Arc::new(CountingExecutor::new());
    let cache = Arc::new(CredentialCache::new(Arc::new(SystemClock), executor));
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .expect("an empty config loads");
    let snapshot = Arc::new(CatalogSnapshot::from(catalog));
    let model_cost = Arc::new(CatalogStore::from(snapshot));
    let counter =
        runtime_counter(&config, &transport_client, &model_cost).expect("the token counter builds");
    let llm = VertexLlm {
        cache: Arc::clone(&cache),
        refresh: Arc::new(CredentialRefresh::new(cache, TaskTracker::new())),
    };
    let credentials =
        CredentialCache::new(Arc::new(SystemClock), Arc::new(CountingExecutor::new()));
    let partner = ProductionHandlers::new(credentials, Arc::default()).unwrap();
    VertexChatRuntime {
        capabilities: CatalogLookup {
            catalog: model_cost,
        },
        llm,
        clients: Clients {
            supplied: None,
            pooled,
        },
        transport: (*transport_client).clone(),
        fetcher: RefuseDownloads,
        counter: Arc::new(counter),
        hooks: silent_hooks().expect("the silent hooks build"),
        partner,
        legacy: LegacyState::new().expect("the cl100k engine builds"),
        secrets: unread_secrets(),
    }
}

// a lookup with no manager over an empty environment, so every get_secret name the chain reaches answers None
pub(super) fn unread_secrets() -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
    }
}

pub(super) fn request(model: &str, stream: bool) -> VertexChatRequest {
    let source: &[u8] = if stream {
        br#"{"messages":[{"role":"user","content":"hi"}],"stream":true}"#
    } else {
        br#"{"messages":[{"role":"user","content":"hi"}]}"#
    };
    let parsed = ChatRequest::parse(source).expect("the request parses");
    VertexChatRequest {
        entry: VertexEntry::Normal,
        model: String::from(model),
        request: parsed,
        project: Some(String::from("oracle-project")),
        location: Some(String::from("us-central1")),
        credentials: Some(SecretString::from(String::from(
            r#"{"type": "authorized_user"}"#,
        ))),
        project_alias: None,
        location_alias: None,
        credentials_alias: None,
        project_secondary: None,
        location_secondary: None,
        credentials_secondary: None,
        base_model: None,
        api_base: Some(String::from("https://vertex.example")),
        api_key: None,
        timeout: Duration::from_secs(30),
    }
}

// the resolution core hands the leaf: the legacy wrap is a literal true stream on a synchronous call
fn supplied_request(model: &str, stream: bool) -> VertexChatRequest {
    let mut call = request(model, stream);
    let source: &[u8] = if stream {
        br#"{"messages":[{"role":"user","content":"hi"}],"stream":true,"headers":{"x-body":"one","x-shared":"body","X-Trace":"body"},"extra_headers":{"x-shared":"extra","x-extra":"two","x-trace":"extra","authorization":"Bearer caller","content-type":"text/plain"}}"#
    } else {
        br#"{"messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body","X-Trace":"body"},"extra_headers":{"x-shared":"extra","x-extra":"two","x-trace":"extra","authorization":"Bearer caller","content-type":"text/plain"}}"#
    };
    call.request = ChatRequest::parse(source).expect("the supplied request parses");
    call
}

fn reversed_supplied_request(model: &str) -> VertexChatRequest {
    let mut call = request(model, false);
    let source = br#"{"messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body","x-trace":"body"},"extra_headers":{"x-shared":"extra","x-extra":"two","X-Trace":"extra","authorization":"Bearer caller","content-type":"text/plain"}}"#;
    call.request = ChatRequest::parse(source).expect("the reversed request parses");
    call
}

pub(super) fn resolution(route: Route, legacy_stream: bool) -> Resolution {
    let mut optional_params = Extra::new();
    if legacy_stream {
        optional_params.insert(String::from("stream"), Json::Bool(true));
    }
    // B1301's decoder requires all three fields of an authorized_user document, not just its type
    let text = String::from(concat!(
        r#"{"type": "authorized_user", "client_id": "oracle-client", "#,
        r#""client_secret": "oracle-secret", "refresh_token": "oracle-refresh"}"#,
    ));
    let credentials = ConfiguredCredentials::from_text(text).expect("the credential decodes");
    Resolution {
        entry: Entry::Normal,
        route,
        project: Some(String::from("oracle-project")),
        location: Some(String::from("us-central1")),
        credentials: Some(credentials),
        api_base: Some(String::from("https://vertex.example")),
        api_key: None,
        optional_params,
        litellm_params: Extra::new(),
        legacy_stream,
    }
}

// the resolution with the caller's own optional params, which the option mapping reads
fn resolution_with_options(route: Route, optional_params: Extra) -> Resolution {
    let mut resolution = resolution(route, false);
    resolution.optional_params = optional_params;
    resolution
}

// the startup snapshot the server passes beside each call
pub(super) fn dispatch_settings() -> VertexDispatchSettings {
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load("{}")
    .expect("an empty config loads");
    config
        .sections
        .vertex_dispatch_settings(&lookup)
        .expect("the vertex settings resolve")
}

fn frame_of(frame: Result<Vec<u8>, VertexFrameFailure>) -> Frame {
    let bytes = frame.expect("the frame encodes");
    let text = String::from_utf8(bytes).expect("the frame is text");
    let payload = text
        .strip_prefix("data: ")
        .expect("the frame is an SSE data line");
    let event = payload
        .strip_suffix("\n\n")
        .expect("the frame ends its event");
    serde_json::from_str(event).expect("the frame is JSON")
}

async fn all_frames(frames: &mut VertexFrameStream) -> Vec<Frame> {
    let mut collected = Vec::new();
    while let Some(frame) = frames.next().await {
        collected.push(frame_of(frame));
    }
    collected
}

fn sent_json(bytes: &[u8]) -> Completed {
    serde_json::from_slice(bytes).expect("the answer is JSON")
}

// LiteLLM wraps a legacy answer only for a literal true stream on a synchronous call, which is the text streamer
#[tokio::test]
async fn a_legacy_sync_stream_is_wrapped_by_the_sync_binder() {
    let predictions = FakePredictions::new("hello");
    let answer = legacy_with(
        &composed(),
        &request("text-bison", true),
        &resolution(Route::Legacy, true),
        &predictions,
        &dispatch_settings(),
    )
    .await
    .expect("the legacy answer streams");
    let VertexChatAnswer::Stream { mut frames, .. } = answer else {
        panic!("a legacy stream answers with frames");
    };
    let published = all_frames(&mut frames).await;
    assert_eq!(published.len(), 2);
    assert_eq!(
        published[0].choices[0].delta.role.as_deref(),
        Some("assistant")
    );
    assert_eq!(
        published[0].choices[0].delta.content.as_deref(),
        Some("hello")
    );
    assert_eq!(
        published[1].choices[0].finish_reason.as_deref(),
        Some("stop")
    );
    let seen = predictions.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].token.expose_secret(), "oracle-access-token");
    assert_eq!(seen[0].project, "oracle-project");
    assert_eq!(seen[0].location, "us-central1");
    assert_eq!(seen[0].options.get("stream"), None);
}

// an asynchronous call leaves the selection to the delegated binder, whose text reply becomes a ModelResponse
#[tokio::test]
async fn a_legacy_buffered_call_answers_a_model_response() {
    let predictions = FakePredictions::new("hello");
    let answer = legacy_with(
        &composed(),
        &request("text-bison", false),
        &resolution(Route::Legacy, false),
        &predictions,
        &dispatch_settings(),
    )
    .await
    .expect("the legacy answer completes");
    let VertexChatAnswer::Complete { body, .. } = answer else {
        panic!("a buffered legacy answer is a body");
    };
    let completed = sent_json(&body);
    assert_eq!(completed.choices.len(), 1);
    assert_eq!(
        completed.choices[0].message.role.as_deref(),
        Some("assistant")
    );
    assert_eq!(
        completed.choices[0].message.content.as_deref(),
        Some("hello")
    );
    assert_eq!(completed.usage.prompt, 7);
    assert_eq!(completed.usage.completion, 5);
    assert_eq!(completed.usage.total, 12);
}

// The options a legacy stream of the model sends once the store held the source and then an empty map
async fn legacy_stream_options(source: &str, model: &str) -> Extra {
    let predictions = FakePredictions::new("hello");
    let mut optional_params = Extra::new();
    optional_params.insert(
        String::from("max_tokens"),
        Json::Number(Number::from(5_i64)),
    );
    optional_params.insert(String::from("stream"), Json::Bool(true));
    optional_params.insert(String::from("stream_options"), Json::Object(Extra::new()));
    let runtime = composed();
    runtime
        .capabilities
        .catalog
        .store(Arc::new(CatalogSnapshot::from(model_catalog(source))));
    runtime.capabilities.catalog.store(Arc::default());
    let answer = legacy_with(
        &runtime,
        &request(model, true),
        &resolution_with_options(Route::Legacy, optional_params),
        &predictions,
        &dispatch_settings(),
    )
    .await
    .expect("the chat model streams");
    let VertexChatAnswer::Stream { mut frames, .. } = answer else {
        panic!("a chat stream answers with frames");
    };
    let _published = all_frames(&mut frames).await;
    predictions.seen().swap_remove(0).options
}

// LiteLLM maps a publisher model's options with VertexGeminiConfig before the non-Gemini handler builds its predict call
#[tokio::test]
async fn legacy_publisher_dispatch_follows_a_swapped_cost_map() {
    let options = legacy_stream_options(
        r#"{"chat-live":{"litellm_provider":"vertex_ai-chat-models","mode":"chat"}}"#,
        "chat-live",
    )
    .await;
    assert!(matches!(
        options.get("max_output_tokens"),
        Some(Json::Number(number)) if number.as_i64() == Some(5)
    ));
    assert_eq!(options.get("max_tokens"), None);
    assert_eq!(options.get("stream_options"), None);
    assert_eq!(options.get("stream"), None);
    chat_streaming_body("hi", &options).expect("the mapped options fit the prediction binder");
}

// LiteLLM's add_known_models walks the expanded map, so an alias joins its entry's publisher set
#[tokio::test]
async fn a_publisher_alias_maps_its_options() {
    let options = legacy_stream_options(
        r#"{"chat-canonical":{"litellm_provider":"vertex_ai-chat-models","mode":"chat","aliases":["chat-alias"]}}"#,
        "chat-alias",
    )
    .await;
    assert_eq!(options.get("max_tokens"), None);
    assert!(options.contains_key("max_output_tokens"));
}

// a model outside the publisher sets copies the caller's OpenAI names into its custom endpoint instance
#[tokio::test]
async fn a_custom_endpoint_keeps_the_caller_openai_names() {
    let predictions = FakePredictions::new("hello");
    let mut optional_params = Extra::new();
    optional_params.insert(
        String::from("max_tokens"),
        Json::Number(Number::from(5_i64)),
    );
    let failed = legacy_with(
        &composed(),
        &request("my-endpoint", false),
        &resolution_with_options(Route::Legacy, optional_params),
        &predictions,
        &dispatch_settings(),
    )
    .await;
    let Err(_failure) = failed else {
        panic!("the empty prediction list fails");
    };
    let endpoints = predictions.endpoints();
    assert_eq!(endpoints.len(), 1);
    let Some(Json::Object(instance)) = endpoints[0].instances.first() else {
        panic!("the custom call sends one instance");
    };
    assert!(matches!(
        instance.get("max_tokens"),
        Some(Json::Number(number)) if number.as_i64() == Some(5)
    ));
}

// a chunk whose text is empty is dropped, and only the first text chunk names the assistant role
#[tokio::test]
async fn a_legacy_stream_skips_an_empty_chunk_and_names_the_role_once() {
    let mut predictions = FakePredictions::new("hello");
    predictions.chunks = vec![
        LegacyChunk {
            text: String::new(),
        },
        LegacyChunk {
            text: String::from("hell"),
        },
        LegacyChunk {
            text: String::from("o"),
        },
    ];
    let answer = legacy_with(
        &composed(),
        &request("text-bison", true),
        &resolution(Route::Legacy, true),
        &predictions,
        &dispatch_settings(),
    )
    .await
    .expect("the legacy answer streams");
    let VertexChatAnswer::Stream { mut frames, .. } = answer else {
        panic!("a legacy stream answers with frames");
    };
    let published = all_frames(&mut frames).await;
    assert_eq!(published.len(), 3);
    assert_eq!(
        published[0].choices[0].delta.role.as_deref(),
        Some("assistant")
    );
    assert_eq!(
        published[0].choices[0].delta.content.as_deref(),
        Some("hell")
    );
    assert_eq!(published[1].choices[0].delta.role, None);
    assert_eq!(published[1].choices[0].delta.content.as_deref(), Some("o"));
    assert_eq!(
        published[2].choices[0].finish_reason.as_deref(),
        Some("stop")
    );
}

// LiteLLM's wrapper stringifies the whole fake ModelResponse, a repr docs/compatibility.md does not port; betterlite sends its text
#[tokio::test]
async fn a_code_model_fake_stream_keeps_its_text() {
    let predictions = FakePredictions::new("hello");
    let answer = legacy_with(
        &composed(),
        &request("code-bison", true),
        &resolution(Route::Legacy, true),
        &predictions,
        &dispatch_settings(),
    )
    .await
    .expect("the code model streams its one response");
    let VertexChatAnswer::Stream { mut frames, .. } = answer else {
        panic!("the code model answers with frames");
    };
    let published = all_frames(&mut frames).await;
    assert_eq!(published.len(), 2);
    assert_eq!(
        published[0].choices[0].delta.content.as_deref(),
        Some("hello")
    );
    assert_eq!(
        published[1].choices[0].finish_reason.as_deref(),
        Some("stop")
    );
}

// the agent leaf relays the adapter's chunks, and the resolved project, location and token reach the request
#[tokio::test]
async fn an_agent_stream_carries_the_resolved_credentials() {
    let chunk = b"data: {\"content\":{\"parts\":[{\"text\":\"hello\"}]}}\n\n".to_vec();
    let transport = Arc::new(FakeTransport::new(200, vec![Ok(chunk)]));
    let shared: Arc<FakeTransport> = Arc::clone(&transport);
    let sent: Arc<dyn StreamTransport> = shared;
    let answer = agent_with(
        &composed(),
        &request("agent_engine/1234567890", true),
        &resolution(Route::AgentEngine, false),
        sent,
    )
    .await
    .expect("the agent stream opens");
    let VertexChatAnswer::Stream { mut frames, .. } = answer else {
        panic!("an agent stream answers with frames");
    };
    let published = all_frames(&mut frames).await;
    assert_eq!(published.len(), 1);
    assert_eq!(
        published[0].choices[0].delta.role.as_deref(),
        Some("assistant")
    );
    assert_eq!(
        published[0].choices[0].delta.content.as_deref(),
        Some("hello")
    );
    let seen = transport.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer oracle-access-token")
    );
    assert_eq!(
        seen[0].url,
        "https://us-central1-aiplatform.googleapis.com/v1beta1/projects/oracle-project/locations/us-central1/reasoningEngines/1234567890:streamQuery"
    );
    assert_eq!(seen[0].deadline, Duration::from_secs(30));
}

fn assert_agent_headers(sent: &Sent) {
    let headers = &sent.headers;
    assert_eq!(headers.get("x-body").unwrap(), "one");
    assert_eq!(headers.get("x-shared").unwrap(), "extra");
    assert_eq!(headers.get("x-extra").unwrap(), "two");
    let values = |name: &str| {
        headers
            .get_all(name)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        values("authorization"),
        ["Bearer caller", "Bearer oracle-access-token"]
    );
    assert_eq!(values("content-type"), ["text/plain", "application/json"]);
    assert_eq!(values("x-trace"), ["body", "extra"]);
    let authorization = headers.get_all(AUTHORIZATION);
    assert!(
        authorization.iter().all(HeaderValue::is_sensitive),
        "the resolved token stays sensitive"
    );
    let printed = format!("{headers:?}");
    assert!(!printed.contains("oracle-access-token"), "{printed}");
    assert!(!printed.contains("Bearer caller"), "{printed}");
}

#[tokio::test]
async fn an_agent_call_sends_the_supplied_headers_buffered() {
    let reply = br#"{"content":{"parts":[{"text":"hello"}]}}"#.to_vec();
    let transport = Arc::new(FakeTransport::new(200, vec![Ok(reply)]));
    let shared: Arc<FakeTransport> = Arc::clone(&transport);
    let sent: Arc<dyn StreamTransport> = shared;
    agent_with(
        &composed(),
        &supplied_request("agent_engine/1234567890", false),
        &resolution(Route::AgentEngine, false),
        sent,
    )
    .await
    .expect("the agent call answers");
    let seen = transport.seen();
    assert_eq!(seen.len(), 1);
    assert_agent_headers(&seen[0]);
}

#[tokio::test]
async fn an_agent_stream_sends_the_supplied_headers() {
    let chunk = b"data: {\"content\":{\"parts\":[{\"text\":\"hello\"}]}}\n\n".to_vec();
    let transport = Arc::new(FakeTransport::new(200, vec![Ok(chunk)]));
    let shared: Arc<FakeTransport> = Arc::clone(&transport);
    let sent: Arc<dyn StreamTransport> = shared;
    let answer = agent_with(
        &composed(),
        &supplied_request("agent_engine/1234567890", true),
        &resolution(Route::AgentEngine, false),
        sent,
    )
    .await
    .expect("the agent stream opens");
    assert!(matches!(answer, VertexChatAnswer::Stream { .. }));
    let seen = transport.seen();
    assert_eq!(seen.len(), 1);
    assert_agent_headers(&seen[0]);
}

#[tokio::test]
async fn an_agent_call_keeps_lowercase_body_trace_before_uppercase_extra() {
    let reply = br#"{"content":{"parts":[{"text":"hello"}]}}"#.to_vec();
    let transport = Arc::new(FakeTransport::new(200, vec![Ok(reply)]));
    let shared: Arc<FakeTransport> = Arc::clone(&transport);
    let sent: Arc<dyn StreamTransport> = shared;
    agent_with(
        &composed(),
        &reversed_supplied_request("agent_engine/1234567890"),
        &resolution(Route::AgentEngine, false),
        sent,
    )
    .await
    .expect("the agent call answers");
    let seen = transport.seen();
    assert_eq!(seen.len(), 1);
    assert_agent_headers(&seen[0]);
}

// the deadline wrapper reports the kind of the client it wraps, which the adapter compares with the call's own
#[test]
fn a_deadline_wrapper_keeps_the_client_kind() {
    let inner: Arc<dyn StreamTransport> = Arc::new(FakeTransport::new(200, Vec::new()));
    let wrapped = DeadlineTransport {
        inner,
        deadline: Duration::from_secs(5),
    };
    assert_eq!(wrapped.kind(), ClientKind::Asynchronous);
}

// the buffered agent call sends the same resolved credentials, and a refused one keeps the provider's status
#[tokio::test]
async fn an_agent_error_keeps_the_provider_status() {
    let refusal = br#"{"error":{"code":403,"message":"denied"}}"#.to_vec();
    let transport = Arc::new(FakeTransport::new(403, vec![Ok(refusal)]));
    let shared: Arc<FakeTransport> = Arc::clone(&transport);
    let sent: Arc<dyn StreamTransport> = shared;
    let failure = match agent_with(
        &composed(),
        &request("agent_engine/1234567890", false),
        &resolution(Route::AgentEngine, false),
        sent,
    )
    .await
    {
        Ok(_answer) => panic!("the provider refuses the call"),
        Err(failure) => failure,
    };
    let VertexChatFailure::Provider { status, body, .. } = failure else {
        panic!("a refused agent call is a provider failure");
    };
    assert_eq!(status, 403);
    let text = from_utf8(&body).expect("the error body is text");
    assert!(text.contains("\"code\":\"403\""));
    let seen = transport.seen();
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer oracle-access-token")
    );
    assert_eq!(seen[0].deadline, Duration::from_secs(30));
}

// the buffered agent answer counts its usage with gpt-3.5-turbo: the messages add the reply priming, the text does not
#[tokio::test]
async fn a_buffered_agent_answer_counts_its_usage() {
    let reply = br#"{"content":{"parts":[{"text":"hello hello hello"}]}}"#.to_vec();
    let transport = Arc::new(FakeTransport::new(200, vec![Ok(reply)]));
    let shared: Arc<FakeTransport> = Arc::clone(&transport);
    let sent: Arc<dyn StreamTransport> = shared;
    let answer = agent_with(
        &composed(),
        &request("agent_engine/1234567890", false),
        &resolution(Route::AgentEngine, false),
        sent,
    )
    .await
    .expect("the agent call answers");
    let VertexChatAnswer::Complete { body, .. } = answer else {
        panic!("a buffered agent call is complete");
    };
    let completed = sent_json(&body);
    let prompt = completed.usage.prompt;
    let completion = completed.usage.completion;
    assert!(
        prompt > 1_i64,
        "the messages count with the reply priming, not {prompt}"
    );
    assert!(completion > 1_i64, "the text count, not {completion}");
    assert_eq!(
        completed.usage.total,
        prompt
            .checked_add(completion)
            .expect("the counts are small")
    );
}

// a buffered agent body exactly at the cap still reads; only what passes the cap is refused
#[tokio::test]
async fn an_agent_body_at_the_limit_is_read() {
    let chunk = vec![0_u8; MAX_RESPONSE_BYTES];
    let chunks = stream::iter(vec![Ok::<Vec<u8>, HttpError>(chunk)]).boxed();
    let head = StreamHead {
        status: 200,
        chunks,
    };
    let (status, body) = read_body(head).await.expect("a body at the cap is read");
    assert_eq!(status, 200);
    assert_eq!(body.len(), MAX_RESPONSE_BYTES);
}

// the buffered agent body stops at the same 16 MiB cap betterlite-http puts on a buffered response
#[tokio::test]
async fn an_agent_body_over_the_limit_is_a_transport_failure() {
    let transport = Arc::new(FakeTransport::new(
        200,
        vec![Ok(vec![0_u8; MAX_RESPONSE_BYTES]), Ok(vec![0_u8; 1])],
    ));
    let shared: Arc<FakeTransport> = Arc::clone(&transport);
    let sent: Arc<dyn StreamTransport> = shared;
    let failure = match agent_with(
        &composed(),
        &request("agent_engine/1234567890", false),
        &resolution(Route::AgentEngine, false),
        sent,
    )
    .await
    {
        Ok(_answer) => panic!("a body over the cap is not an answer"),
        Err(failure) => failure,
    };
    let VertexChatFailure::Transport {
        source: TransportError::BodyTooLarge { limit },
    } = failure
    else {
        panic!("an oversized agent body is a body-too-large transport failure");
    };
    assert_eq!(limit, MAX_RESPONSE_BYTES);
}

pub(super) async fn text_agent() {
    use crate::prepared::tests::text_headers as fixture;
    let reply = br#"{"content":{"parts":[{"text":"hello"}]}}"#.to_vec();
    let transport = Arc::new(FakeTransport::new(200, vec![Ok(reply)]));
    let runtime = composed();
    let mut call = request("agent_engine/1234567890", false);
    fixture::attach_chat(&mut call.request);
    let resolved = resolution(Route::AgentEngine, false);
    let shared: Arc<FakeTransport> = Arc::clone(&transport);
    agent_with(&runtime, &call, &resolved, shared)
        .await
        .unwrap();
    let sent = transport.seen();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].headers["x-trace"], "visible");
    assert_eq!(sent[0].headers["cookie"], "credential-sentinel");
    assert!(sent[0].headers["cookie"].is_sensitive());
}
