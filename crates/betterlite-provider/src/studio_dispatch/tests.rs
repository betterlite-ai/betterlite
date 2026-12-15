#![cfg(test)]

use std::collections::BTreeSet;
use std::future::{Future, ready};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::studio_identity::Settings as StudioSettings;
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_core::api::studio_bindings::error::StudioBindingError;
use betterlite_core::api::studio_bindings::headers::header_map;
use betterlite_core::api::studio_bindings::image::{
    ImageEditRequest, ImageGenerationRequest, StudioImageEdit as _, StudioImageGeneration as _,
};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::params::ParameterError;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::api::transcription_contract::{
    AudioTranscriptionData, AudioTranscriptionRequestData,
};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::vertex::{VertexChatRequest, VertexEntry};
use betterlite_openai::embedding::{EmbeddingInput, EmbeddingRequest, EncodingFormat};
use betterlite_openai::openai_base_config::{CatalogCapabilities, Object as JsonObject};
use betterlite_prompts::arguments::json::{Json, Object as StudioObject};
use betterlite_vertex::gemini_embedding_call::transport::EmbeddingTransport;
use betterlite_vertex::google_count_tokens::transport::CountTransport;
use betterlite_vertex::google_genai_guardrail::CALL_TYPES;
use betterlite_vertex::google_native_content::capabilities::SUPPORTED_OPTIONS;
use betterlite_vertex::model_policy::capabilities::VertexCapabilityProvider;
use betterlite_vertex::studio_agents::request::AgentParams;
use betterlite_vertex::studio_agents::urls::collection_target;
use betterlite_vertex::studio_file_search::config::capabilities as file_search_capabilities;
use betterlite_vertex::studio_identity::models::ModelsTransport;
use betterlite_vertex::studio_image_generation::settings::{
    DEFAULT_API_BASE, Settings as ImageSettings,
};
use betterlite_vertex::studio_interactions::credentials::RequestHeaders;
use betterlite_vertex::studio_veo_request::SUPPORTED_OPENAI_PARAMS;
use http::HeaderMap;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::Number;

use super::embedding;
use super::native::image::GeminiImages;
use super::native::transcription::{GeminiTranscription, TranscriptionCall, TranscriptionRequest};
use super::{Gemini, GeminiRequest};

mod media;
mod native_families;
use crate::operation::{EmbeddingOperation, OperationError, OperationRequest, OperationResult};
use crate::prepared::PreparedRequest;
use crate::prepared::Upstream;
use crate::prepared::deployment::Deployment;
use crate::provider::Adapter as _;
use crate::vertex_dispatch::VertexAiRequest;
use crate::vertex_dispatch::gemini::studio_capability;

const BATCH_REPLY: &str = r#"{"embeddings":[{"values":[0.1,0.2]},{"values":[0.3,0.4]}]}"#;
const ONE_EMBEDDING_REPLY: &str = r#"{"embeddings":[{"values":[0.1,0.2]}]}"#;
const REJECTED_KEY_REPLY: &str = r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT"}}"#;

fn secret(text: &str) -> SecretString {
    SecretString::from(text)
}

fn deployment(api_key: Option<&str>, api_base: &str) -> Deployment {
    let mut params = IndexMap::new();
    params.insert(
        String::from("model"),
        JsonValue::Text(String::from("text-embedding-004")),
    );
    if let Some(key) = api_key {
        params.insert(String::from("api_key"), JsonValue::Text(key.to_owned()));
    }
    let mut fixture = Deployment::from_params(params).unwrap();
    fixture.api_base = api_base.to_owned();
    fixture
}

fn capabilities() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

fn embedding_operation(request: EmbeddingRequest) -> EmbeddingOperation {
    EmbeddingOperation {
        model: String::from("text-embedding-004"),
        request,
    }
}

fn embedding_request(input: EmbeddingInput) -> EmbeddingRequest {
    EmbeddingRequest {
        model: None,
        input,
        encoding_format: None,
        dimensions: None,
        user: None,
        passthrough: IndexMap::new(),
    }
}

fn unsupported_names(error: OperationError) -> Vec<String> {
    let OperationError::Parameters { source } = error else {
        panic!("the parameters must be a parameter error");
    };
    let ParameterError::Unsupported { names, .. } = source else {
        panic!("the parameters must be unsupported");
    };
    names
}

struct Capture {
    request: Mutex<Option<OutboundRequest>>,
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Capture {
    fn new(body: &str) -> Self {
        Self::with_status(200, body)
    }

    fn with_status(status: u16, body: &str) -> Self {
        Self::with_reply(status, HeaderMap::new(), body.as_bytes().to_vec())
    }

    fn with_bytes(status: u16, body: Vec<u8>) -> Self {
        Self::with_reply(status, HeaderMap::new(), body)
    }

    fn with_reply(status: u16, headers: HeaderMap, body: Vec<u8>) -> Self {
        Self {
            request: Mutex::new(None),
            status,
            headers,
            body,
        }
    }

    fn take(&self) -> OutboundRequest {
        self.request
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap()
    }

    fn reply(&self, request: OutboundRequest) -> UpstreamResponse {
        *self.request.lock().unwrap_or_else(PoisonError::into_inner) = Some(request);
        UpstreamResponse {
            status: self.status,
            headers: self.headers.clone(),
            body: self.body.clone(),
        }
    }
}

impl EmbeddingTransport for Capture {
    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        ready(Ok(self.reply(request)))
    }
}

impl CountTransport for Capture {
    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        ready(Ok(self.reply(request)))
    }
}

impl ModelsTransport for Capture {
    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        ready(Ok(self.reply(request)))
    }
}

fn json_body(captured: &OutboundRequest) -> JsonObject {
    let RequestBody::Json(body) = &captured.body else {
        panic!("the embedding call must post a JSON body");
    };
    serde_json::from_slice(body).unwrap()
}

fn header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .unwrap_or_else(|| panic!("{name} is missing"))
        .to_str()
        .unwrap()
        .to_owned()
}

fn assert_batch_wire(captured: &OutboundRequest) {
    assert_eq!(captured.method.as_str(), "POST");
    assert_eq!(
        captured.url.as_str(),
        "https://generativelanguage.googleapis.com/v1beta/models/text-embedding-004:batchEmbedContents"
    );
    assert_eq!(header(&captured.headers, "x-goog-api-key"), "studio-key");
    assert_eq!(
        header(&captured.headers, "content-type"),
        "application/json; charset=utf-8"
    );
    // LiteLLM's gemini branch leaves batch_embeddings' own 300 second timeout in place
    assert_eq!(captured.deadline, Duration::from_secs(300));
}

fn assert_batch_body(body: &JsonObject) {
    let requests = body.get("requests").unwrap().as_array().unwrap();
    assert_eq!(requests.len(), 2);
    let first = requests[0].as_object().unwrap();
    assert_eq!(
        first.get("model").unwrap().as_str(),
        Some("models/text-embedding-004")
    );
    assert_eq!(first.get("outputDimensionality").unwrap().as_u64(), Some(8));
    assert_eq!(
        first.get("taskType").unwrap().as_str(),
        Some("RETRIEVAL_QUERY")
    );
}

fn assert_batch_reply(decoded: OperationResult) {
    let OperationResult::Embedding(response) = decoded else {
        panic!("an embedding call must decode to an embedding result");
    };
    assert_eq!(response.data.len(), 2);
    assert_eq!(response.model, "text-embedding-004");
    assert_eq!(response.usage.completion_tokens, 0);
    assert!(response.usage.prompt_tokens > 0);
    assert_eq!(response.usage.total_tokens, response.usage.prompt_tokens);
}

#[tokio::test]
async fn studio_embeddings_post_the_batch_operation_with_the_deployment_key() {
    let capture = Capture::new(BATCH_REPLY);
    let mut request = embedding_request(EmbeddingInput::Texts(vec![
        String::from("hello"),
        String::from("world"),
    ]));
    request.dimensions = Some(8);
    request.passthrough.insert(
        String::from("input_type"),
        serde_json::json!("RETRIEVAL_QUERY"),
    );
    let prepared = embedding::prepare(
        &embedding_operation(request),
        &deployment(Some("studio-key"), ""),
    )
    .unwrap();
    embedding::run_with(&prepared, &capture).await.unwrap();

    let captured = capture.take();
    assert_batch_wire(&captured);
    assert_batch_body(&json_body(&captured));

    let decoded = embedding::decode(
        &prepared,
        Upstream::Buffered(UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: Vec::new(),
        }),
    )
    .unwrap();
    assert_batch_reply(decoded);
}

// The batch usage counts the formatted input with the model's tokenizer, as LiteLLM's fallback does
#[tokio::test]
async fn studio_embeddings_count_the_formatted_input_with_the_model_tokenizer() {
    let capture = Capture::new(ONE_EMBEDDING_REPLY);
    let request = embedding_request(EmbeddingInput::Texts(vec![String::from("hello world")]));
    let prepared = embedding::prepare(
        &embedding_operation(request),
        &deployment(Some("studio-key"), ""),
    )
    .unwrap();
    embedding::run_with(&prepared, &capture).await.unwrap();
    let decoded = embedding::decode(
        &prepared,
        Upstream::Buffered(UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: Vec::new(),
        }),
    )
    .unwrap();
    let OperationResult::Embedding(response) = decoded else {
        panic!("an embedding call must decode to an embedding result");
    };
    assert_eq!(response.usage.prompt_tokens, 2);
    assert_eq!(response.usage.total_tokens, 2);
}

// An empty deployment base is absent, not an empty custom base the call would have to filter again
#[test]
fn an_absent_deployment_base_stays_absent_for_the_embedding_call() {
    let request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    let prepared =
        embedding::prepare(&embedding_operation(request), &deployment(None, "")).unwrap();
    assert!(prepared.api_base.is_none());
}

// The adapter never reads the environment: with no deployment key the call fails before any request.
#[tokio::test]
async fn studio_embeddings_never_ask_vertex_for_a_token() {
    let capture = Capture::new(BATCH_REPLY);
    let request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    let prepared =
        embedding::prepare(&embedding_operation(request), &deployment(None, "")).unwrap();
    let error = embedding::run_with(&prepared, &capture).await.unwrap_err();
    assert!(matches!(error, OperationError::MissingApiKey));
    let nothing_sent = capture
        .request
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_none();
    assert!(nothing_sent);
}

#[test]
fn studio_embeddings_reject_a_user_param() {
    let mut request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    request.user = Some(String::from("me"));
    let error =
        embedding::prepare(&embedding_operation(request), &deployment(None, "")).unwrap_err();
    assert_eq!(unsupported_names(error), vec![String::from("user")]);
}

#[test]
fn studio_embeddings_reject_a_base64_encoding() {
    let mut request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    request.encoding_format = Some(EncodingFormat::Base64);
    let error =
        embedding::prepare(&embedding_operation(request), &deployment(None, "")).unwrap_err();
    assert_eq!(
        unsupported_names(error),
        vec![String::from("encoding_format")]
    );
}

// "float" is what the OpenAI SDKs send by default and LiteLLM pops it as a no-op.
#[test]
fn studio_embeddings_accept_a_float_encoding() {
    let mut request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    request.encoding_format = Some(EncodingFormat::Float);
    embedding::prepare(&embedding_operation(request), &deployment(None, "")).unwrap();
}

// litellm.drop_params drops the unsupported names instead of failing the call.
#[test]
fn studio_embeddings_drop_unsupported_params_when_litellm_drops_them() {
    let mut request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    request.user = Some(String::from("me"));
    let mut dropping = deployment(None, "");
    dropping.global_drop_params = true;
    embedding::prepare(&embedding_operation(request), &dropping).unwrap();
}

// The provider copy keeps task_type, taskType and title, and task_type maps over taskType in the batch filter.
#[tokio::test]
async fn studio_embeddings_carry_the_provider_specific_parameters() {
    let capture = Capture::new(ONE_EMBEDDING_REPLY);
    let mut request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    request.dimensions = Some(8);
    request.passthrough.insert(
        String::from("task_type"),
        serde_json::json!("RETRIEVAL_DOCUMENT"),
    );
    request.passthrough.insert(
        String::from("taskType"),
        serde_json::json!("CLASSIFICATION"),
    );
    request
        .passthrough
        .insert(String::from("title"), serde_json::json!("a note"));
    let prepared = embedding::prepare(
        &embedding_operation(request),
        &deployment(Some("studio-key"), ""),
    )
    .unwrap();
    embedding::run_with(&prepared, &capture).await.unwrap();

    let body = json_body(&capture.take());
    let first = body.get("requests").unwrap().as_array().unwrap()[0]
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(first.get("outputDimensionality").unwrap().as_u64(), Some(8));
    assert_eq!(
        first.get("taskType").unwrap().as_str(),
        Some("RETRIEVAL_DOCUMENT")
    );
    assert_eq!(first.get("title").unwrap().as_str(), Some("a note"));
}

// LiteLLM's provider copy skips a None value, so a null title never reaches the batch filter
#[test]
fn studio_embeddings_skip_a_null_provider_parameter() {
    let mut request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    request
        .passthrough
        .insert(String::from("title"), serde_json::Value::Null);
    let prepared =
        embedding::prepare(&embedding_operation(request), &deployment(None, "")).unwrap();
    assert!(!prepared.optional_params.contains_key("title"));
}

// main.py merges headers and then extra_headers, and the batch handler puts them over the auth headers.
#[tokio::test]
async fn studio_embeddings_forward_the_callers_headers() {
    let capture = Capture::new(ONE_EMBEDDING_REPLY);
    let mut request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    request.passthrough.insert(
        String::from("headers"),
        serde_json::to_value(params_object(r#"{"x-scope":"base","x-kept":"yes"}"#)).unwrap(),
    );
    request.passthrough.insert(
        String::from("extra_headers"),
        serde_json::to_value(params_object(r#"{"x-scope":"extra"}"#)).unwrap(),
    );
    let prepared = embedding::prepare(
        &embedding_operation(request),
        &deployment(Some("studio-key"), ""),
    )
    .unwrap();
    embedding::run_with(&prepared, &capture).await.unwrap();

    let captured = capture.take();
    assert_eq!(header(&captured.headers, "x-scope"), "extra");
    assert_eq!(header(&captured.headers, "x-kept"), "yes");
    assert_eq!(header(&captured.headers, "x-goog-api-key"), "studio-key");
}

// A call-level drop_params reaches the shared policy and clears the unsupported user parameter.
#[test]
fn studio_embeddings_honor_a_call_level_drop_params() {
    let mut request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    request.user = Some(String::from("me"));
    request
        .passthrough
        .insert(String::from("drop_params"), serde_json::json!(true));
    embedding::prepare(&embedding_operation(request), &deployment(None, "")).unwrap();
}

// A deployment's additional_drop_params removes dimensions before the mapping, so no outputDimensionality is sent.
#[test]
fn studio_embeddings_honor_a_deployment_additional_drop_params() {
    let mut request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    request.dimensions = Some(8);
    let mut dropping = deployment(None, "");
    dropping.additional_drop_params = vec![String::from("dimensions")];
    let prepared = embedding::prepare(&embedding_operation(request), &dropping).unwrap();
    assert!(prepared.optional_params.is_empty());
}

// A deployment's additional_drop_params keeps the unsupported names from failing the call.
#[test]
fn a_deployment_dropped_user_does_not_fail_the_unsupported_check() {
    let mut request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    request.user = Some(String::from("me"));
    let mut dropping = deployment(None, "");
    dropping.additional_drop_params = vec![String::from("user")];
    embedding::prepare(&embedding_operation(request), &dropping).unwrap();
}

// The 400 text carries "API key not valid.", which _map_vertex_exception answers as a 401 authentication error.
#[tokio::test]
async fn a_rejected_studio_key_is_classified_as_authentication() {
    let capture = Capture::with_status(400, REJECTED_KEY_REPLY);
    let request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    let prepared = embedding::prepare(
        &embedding_operation(request),
        &deployment(Some("studio-key"), ""),
    )
    .unwrap();
    let error = embedding::run_with(&prepared, &capture).await.unwrap_err();
    let OperationError::Provider { response } = error else {
        panic!("a rejected Studio call must stay a provider error");
    };
    assert_eq!(response.status, 401);
}

// A status the shared vertex mapper leaves unclassified answers 500, as B1341's error comment specifies.
#[tokio::test]
async fn an_unclassified_studio_status_falls_back_to_500() {
    let capture = Capture::with_status(418, "teapot");
    let request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    let prepared = embedding::prepare(
        &embedding_operation(request),
        &deployment(Some("studio-key"), ""),
    )
    .unwrap();
    let error = embedding::run_with(&prepared, &capture).await.unwrap_err();
    let OperationError::Provider { response } = error else {
        panic!("a rejected Studio call must stay a provider error");
    };
    assert_eq!(response.status, 500);
}

// A 400 without a mapped phrase keeps its status, as _map_vertex_exception's status branch does.
#[tokio::test]
async fn a_plain_studio_bad_request_keeps_its_status() {
    let capture = Capture::with_status(400, r#"{"error":{"message":"bad argument"}}"#);
    let request = embedding_request(EmbeddingInput::Text(String::from("hello")));
    let prepared = embedding::prepare(
        &embedding_operation(request),
        &deployment(Some("studio-key"), ""),
    )
    .unwrap();
    let error = embedding::run_with(&prepared, &capture).await.unwrap_err();
    let OperationError::Provider { response } = error else {
        panic!("a rejected Studio call must stay a provider error");
    };
    assert_eq!(response.status, 400);
}

#[test]
fn studio_embeddings_reject_token_input() {
    let request = embedding_request(EmbeddingInput::Tokens(vec![1, 2, 3]));
    let error =
        embedding::prepare(&embedding_operation(request), &deployment(None, "")).unwrap_err();
    assert_eq!(unsupported_names(error), vec![String::from("input")]);
}

fn vertex_chat_request() -> VertexAiRequest {
    let chat: ChatRequest =
        serde_json::from_slice(br#"{"messages":[{"role":"user","content":"hi"}]}"#).unwrap();
    VertexAiRequest {
        call: Box::new(VertexChatRequest {
            entry: VertexEntry::Beta,
            model: String::from("gemini-2.5-flash"),
            request: chat,
            project: None,
            location: None,
            credentials: None,
            project_alias: None,
            location_alias: None,
            credentials_alias: None,
            project_secondary: None,
            location_secondary: None,
            credentials_secondary: None,
            base_model: None,
            api_base: None,
            api_key: Some(secret("studio-key")),
            timeout: Duration::from_secs(30),
        }),
        settings: VertexDispatchSettings::default(),
        runtime: None,
    }
}

#[test]
fn gemini_chat_requests_use_the_shared_vertex_dispatch() {
    let prepared = Gemini
        .prepare(
            &OperationRequest::VertexAi(vertex_chat_request()),
            &deployment(None, ""),
            &capabilities(),
        )
        .unwrap();
    assert!(matches!(prepared, PreparedRequest::VertexAi(_)));
}

#[test]
fn gemini_answers_other_operations_as_an_unavailable_adapter() {
    let error = Gemini
        .prepare(
            &OperationRequest::Gemini(GeminiRequest),
            &deployment(None, ""),
            &capabilities(),
        )
        .unwrap_err();
    let OperationError::UnavailableAdapter { provider } = error else {
        panic!("an uninstalled operation must answer as unavailable");
    };
    assert_eq!(provider, "gemini");
}

#[test]
fn the_embedding_prepare_is_wired_into_the_gemini_adapter() {
    let request = OperationRequest::Embedding(Box::new(embedding_operation(embedding_request(
        EmbeddingInput::Text(String::from("hello")),
    ))));
    let prepared = Gemini
        .prepare(&request, &deployment(None, ""), &capabilities())
        .unwrap();
    assert!(matches!(prepared, PreparedRequest::Gemini(_)));
}

fn image_settings(environment_key: Option<&str>) -> ImageSettings {
    ImageSettings {
        gemini_api_key: environment_key.map(secret),
        api_base: String::from(DEFAULT_API_BASE),
    }
}

fn generation_request(api_key: Option<&str>) -> ImageGenerationRequest {
    ImageGenerationRequest {
        model: String::from("imagen-4.0-generate-001"),
        prompt: String::from("a lighthouse"),
        optional_params: StudioObject::from([(
            String::from("n"),
            Json::Number(Number::from(2_u32)),
        )]),
        api_key: api_key.map(secret),
        api_base: None,
        image_size_support: None,
    }
}

fn assert_imagen_body(body: &StudioObject) {
    let listed = body.get("instances").unwrap();
    let Json::List(instances) = listed else {
        panic!("the imagen body must hold an instances list");
    };
    let Json::Object(instance) = &instances[0] else {
        panic!("an image instance must be an object");
    };
    assert_eq!(
        instance.get("prompt"),
        Some(&Json::Text(String::from("a lighthouse")))
    );
    let given = body.get("parameters").unwrap();
    let Json::Object(mapped) = given else {
        panic!("the imagen body must hold a parameters object");
    };
    assert_eq!(
        mapped.get("sampleCount"),
        Some(&Json::Number(Number::from(2_u32)))
    );
}

#[test]
fn image_generation_prefers_the_call_key_over_the_gemini_environment_key() {
    let adapter = GeminiImages {
        settings: image_settings(Some("environment-key")),
    };
    let call = adapter
        .generate(&generation_request(Some("call-key")))
        .unwrap();
    assert_eq!(
        call.url,
        "https://generativelanguage.googleapis.com/v1beta/models/imagen-4.0-generate-001:predict"
    );
    assert_eq!(
        call.headers
            .get("x-goog-api-key")
            .map(secrecy::ExposeSecret::expose_secret),
        Some("call-key")
    );
    assert_eq!(
        call.headers
            .get("Content-Type")
            .map(secrecy::ExposeSecret::expose_secret),
        Some("application/json")
    );
    let body: StudioObject = serde_json::from_slice(&call.body).unwrap();
    assert_imagen_body(&body);
}

#[test]
fn image_generation_falls_back_to_the_gemini_environment_key() {
    let adapter = GeminiImages {
        settings: image_settings(Some("environment-key")),
    };
    let call = adapter.generate(&generation_request(None)).unwrap();
    assert_eq!(
        call.headers
            .get("x-goog-api-key")
            .map(secrecy::ExposeSecret::expose_secret),
        Some("environment-key")
    );
}

#[test]
fn image_generation_without_any_key_names_the_missing_environment_variable() {
    let adapter = GeminiImages {
        settings: image_settings(None),
    };
    let error = adapter.generate(&generation_request(None)).unwrap_err();
    assert_eq!(error.to_string(), "GEMINI_API_KEY is not set");
}

// The transport's map marks the key it carries, and the Content-Type beside it stays printable.
#[test]
fn the_image_transport_map_marks_the_studio_key_sensitive() {
    let adapter = GeminiImages {
        settings: image_settings(Some("studio-key")),
    };
    let call = adapter.generate(&generation_request(None)).unwrap();
    let headers = header_map(&call.headers).unwrap();
    assert!(headers.get("x-goog-api-key").unwrap().is_sensitive());
    assert!(!headers.get("Content-Type").unwrap().is_sensitive());
}

// A leaf failure keeps its own credential type and message, so a caller can still tell it from a body failure.
#[test]
fn an_image_credential_failure_stays_a_typed_binding_error() {
    let adapter = GeminiImages {
        settings: image_settings(None),
    };
    let error = adapter.generate(&generation_request(None)).unwrap_err();
    let StudioBindingError::Credential { source } = error else {
        panic!("a missing Studio key must stay a credential error");
    };
    assert_eq!(source.to_string(), "GEMINI_API_KEY is not set");
}

#[test]
fn image_edits_read_their_mime_through_the_core_injection() {
    let adapter = GeminiImages {
        settings: image_settings(Some("studio-key")),
    };
    let request = ImageEditRequest {
        model: String::from("gemini-2.5-flash-image"),
        prompt: Some(String::from("add a hat")),
        images: vec![vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]],
        optional_params: StudioObject::new(),
        api_key: None,
        api_base: None,
    };
    let call = adapter.edit(&request).unwrap();
    assert_eq!(
        call.url,
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash-image:generateContent"
    );
    assert_eq!(
        call.headers
            .get("x-goog-api-key")
            .map(secrecy::ExposeSecret::expose_secret),
        Some("studio-key")
    );
    let body = String::from_utf8(call.body).unwrap();
    assert!(body.contains("\"mimeType\":\"image/png\""));
    // the PNG signature in base64
    assert!(body.contains("iVBORw0KGgo="));
    assert!(body.contains("add a hat"));
}

fn audio() -> ProcessedAudioFile {
    ProcessedAudioFile {
        file_content: b"audio".to_vec(),
        filename: String::from("clip.flac"),
        content_type: String::from("audio/flac"),
    }
}

fn transcription_settings() -> StudioSettings {
    StudioSettings {
        environment_key: Some(secret("studio-key")),
        generic_api_key: None,
        api_base: String::from("https://generativelanguage.googleapis.com"),
    }
}

fn params_object(source: &str) -> JsonObject {
    serde_json::from_str(source).unwrap()
}

fn assert_transcription_call(call: &TranscriptionCall) {
    assert_eq!(
        call.url,
        "https://generativelanguage.googleapis.com/v1beta/interactions"
    );
    assert_studio_headers(&call.headers);
}

fn assert_studio_headers(headers: &RequestHeaders) {
    assert_eq!(
        headers
            .get("x-goog-api-key")
            .map(secrecy::ExposeSecret::expose_secret),
        Some("studio-key")
    );
    assert_eq!(
        headers
            .get("Api-Revision")
            .map(secrecy::ExposeSecret::expose_secret),
        Some("2026-05-20")
    );
}

fn assert_transcription_body(data: &AudioTranscriptionRequestData) {
    let AudioTranscriptionData::Object(body) = &data.data else {
        panic!("a transcription call must post a JSON body");
    };
    assert_eq!(
        body.get("model").unwrap().as_str(),
        Some("gemini-2.5-flash")
    );
    let input = body.get("input").unwrap().as_array().unwrap();
    assert_eq!(input[0].get("type").unwrap().as_str(), Some("audio"));
    assert_eq!(input[0].get("data").unwrap().as_str(), Some("YXVkaW8="));
    assert_eq!(
        input[0].get("mime_type").unwrap().as_str(),
        Some("audio/flac")
    );
    let generation = body
        .get("generation_config")
        .unwrap()
        .as_object()
        .unwrap()
        .get("transcription_config")
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(
        generation
            .get("language_codes")
            .unwrap()
            .as_array()
            .unwrap()[0]
            .as_str(),
        Some("en-US")
    );
}

#[test]
fn transcription_normalizes_the_language_and_posts_an_interaction() {
    let adapter = GeminiTranscription {
        settings: transcription_settings(),
    };
    let non_default = params_object(r#"{"language":"en","response_format":"json"}"#);
    let optional = JsonObject::new();
    let caller = IndexMap::new();
    let clip = audio();
    let request = TranscriptionRequest {
        model: "gemini-2.5-flash",
        audio: &clip,
        non_default_params: &non_default,
        optional_params: &optional,
        caller_headers: &caller,
        api_key: None,
        api_base: None,
    };
    let call = adapter.prepare(&request).unwrap();
    assert_transcription_call(&call);
    assert_transcription_body(&call.data);
}

#[test]
fn transcription_without_a_key_fails_with_the_missing_key_status() {
    let adapter = GeminiTranscription::default();
    let non_default = JsonObject::new();
    let optional = JsonObject::new();
    let caller = IndexMap::new();
    let clip = audio();
    let request = TranscriptionRequest {
        model: "gemini-2.5-flash",
        audio: &clip,
        non_default_params: &non_default,
        optional_params: &optional,
        caller_headers: &caller,
        api_key: None,
        api_base: None,
    };
    let error = adapter.prepare(&request).unwrap_err();
    assert_eq!(error.status_code(), Some(401));
    assert_eq!(
        error.to_string(),
        "Google API key is required. Set GOOGLE_API_KEY or GEMINI_API_KEY."
    );
}

// LiteLLM's get_supported_openai_params and supports_... answer for the transcription endpoint
#[test]
fn transcription_lists_litellms_supported_params_and_subtitle_support() {
    let adapter = GeminiTranscription::default();
    assert_eq!(
        adapter.supported_openai_params(),
        vec![
            String::from("language"),
            String::from("response_format"),
            String::from("timestamp_granularities"),
        ]
    );
    const { assert!(GeminiTranscription::SUPPORTS_SUBTITLE_SYNTHESIS) };
}

// The native family leaves stay public for the later API tasks; this reads one item from each.
#[test]
fn the_native_capability_families_stay_reachable() {
    assert_eq!(CALL_TYPES.len(), 4);
    assert_eq!(SUPPORTED_OPENAI_PARAMS.len(), 5);
    assert_eq!(SUPPORTED_OPTIONS.len(), 30);
    let params = AgentParams {
        api_key: None,
        api_base: None,
        base_agent: None,
        instructions: None,
        base_environment: None,
        page_size: None,
        page_token: None,
    };
    let target = collection_target(&params, &StudioSettings::default());
    assert_eq!(
        target.url,
        "https://generativelanguage.googleapis.com/v1beta/agents"
    );
    assert_eq!(
        file_search_capabilities().supported_params,
        ["max_num_results", "filters"]
    );
}

#[test]
fn the_studio_model_prefix_is_the_slug_the_chat_dispatch_strips() {
    assert_eq!(super::MODEL_PREFIX, "gemini/");
}

// LiteLLM's get_llm_provider drops the gemini/ slug and hands the model to the Studio arm
#[test]
fn the_gemini_prefix_chooses_the_studio_capability_and_leaves_the_model() {
    assert_eq!(
        studio_capability("gemini/gemini-2.5-flash", VertexEntry::Beta),
        ("gemini-2.5-flash", VertexCapabilityProvider::Gemini)
    );
    assert_eq!(
        studio_capability("gemini-2.5-flash", VertexEntry::Beta),
        ("gemini-2.5-flash", VertexCapabilityProvider::VertexAiBeta)
    );
}
