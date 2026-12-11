use std::future::Future;
use std::str;
use std::time::Duration;

use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_core::api::studio_bindings::StudioBindingError;
use betterlite_core::api::studio_bindings::headers::header_map;
use betterlite_core::operation::image_generation::ImageGenerationResult;
use betterlite_error::facts::ProviderErrorFacts;
use betterlite_error::vertex_errors::map_vertex_exception;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::api::transcription_contract::TranscriptionResponse;
use betterlite_openai::chat::deployment::ChatDeployment;
use http::Method;
use http::header::HeaderMap;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;

use super::MODEL_PREFIX;

mod image;
mod transcription;

// B173's pooled client in production and a scripted answer in tests.
pub trait StudioMediaTransport: Send + Sync {
    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send;
}

impl StudioMediaTransport for ProxiedClient {
    async fn send(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        self.send_following(request)
            .await?
            .buffered(self.limits.body_bytes)
            .await
    }
}

// A failed Studio media call, as the mounted route answers it: the status and the carried text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudioFailure {
    pub status: u16,
    pub message: String,
}

// The bare model a gemini/ model_list entry names, which LiteLLM's get_llm_provider strips.
#[must_use]
pub fn studio_model(deployment: &ChatDeployment) -> Option<&str> {
    deployment.litellm_model.strip_prefix(MODEL_PREFIX)
}

impl StudioFailure {
    // LiteLLM wraps a locally raised failure, a missing key or an unparsable body included, as a 500.
    fn internal(message: String) -> Self {
        Self {
            status: 500,
            message,
        }
    }

    // A provider answer takes the status the vertex exception mapping reads out of its text.
    fn upstream(status: u16, body: &[u8]) -> Self {
        let Ok(text) = str::from_utf8(body) else {
            return Self {
                status: mapped_status(status, "").unwrap_or(500),
                message: format!("the {status} answer is not UTF-8 text"),
            };
        };
        Self {
            status: mapped_status(status, text).unwrap_or(500),
            message: text.to_owned(),
        }
    }

    fn binding(error: StudioBindingError) -> Self {
        let status = match &error {
            StudioBindingError::Parameters { .. } => 400,
            StudioBindingError::NotBuilt { .. }
            | StudioBindingError::Credential { .. }
            | StudioBindingError::Request { .. }
            | StudioBindingError::Encode { .. } => 500,
        };
        Self {
            status,
            message: error.to_string(),
        }
    }
}

// The status LiteLLM's vertex exception mapping gives the provider's answer text.
pub(super) fn mapped_status(status: u16, text: &str) -> Option<u16> {
    let facts = ProviderErrorFacts {
        status_code: Some(status),
        status_code_is_synthesized: false,
        message: None,
        body: None,
        headers: None,
        response: None,
        litellm_response_headers: None,
        request: None,
    };
    map_vertex_exception(&facts, text, "gemini", None).map(|class| class.metadata().status_code)
}

fn bounded(status: u16) -> u16 {
    if (400..=599).contains(&status) {
        status
    } else {
        500
    }
}

pub struct StudioImageInput<'request> {
    pub model: &'request str,
    pub prompt: &'request str,
    pub optional_params: &'request IndexMap<String, Json>,
    pub api_key: Option<&'request SecretString>,
    pub api_base: Option<&'request str>,
    pub created: i64,
    pub timeout: Duration,
}

// B1350's generation call sent over B173's client, then projected into the OpenAI image reply.
pub async fn generate_image<Transport>(
    transport: &Transport,
    settings: &VertexDispatchSettings,
    input: &StudioImageInput<'_>,
) -> Result<ImageGenerationResult, StudioFailure>
where
    Transport: StudioMediaTransport,
{
    let call = image::image_call(settings, input)?;
    let request = outbound_request(
        &call.url,
        call.header_map().map_err(StudioFailure::binding)?,
        call.body,
        input.timeout,
    )?;
    let response = transport
        .send(request)
        .await
        .map_err(|source| StudioFailure::internal(source.to_string()))?;
    let reply = image::image_reply(input.model, &response, input.created)?;
    Ok(ImageGenerationResult {
        body: to_json(&reply)?,
        reply,
    })
}

pub struct StudioTranscriptionInput<'request> {
    pub model: &'request str,
    pub audio: &'request ProcessedAudioFile,
    // the form fields the route received, model included
    pub data: &'request IndexMap<String, Json>,
    pub api_key: Option<&'request SecretString>,
    pub api_base: Option<&'request str>,
    pub timeout: Duration,
}

pub struct StudioTranscriptionReply {
    pub response: TranscriptionResponse,
    pub additional_headers: AdditionalHeaders,
}

// B1366's transcription call sent over B173's client, with the provider answer decoded as its reply.
pub async fn transcribe<Transport>(
    transport: &Transport,
    settings: &VertexDispatchSettings,
    input: &StudioTranscriptionInput<'_>,
) -> Result<StudioTranscriptionReply, StudioFailure>
where
    Transport: StudioMediaTransport,
{
    let call = transcription::transcription_call(settings, input)?;
    let headers = header_map(&call.headers).map_err(StudioFailure::binding)?;
    let body = transcription::audio_body(&call)?;
    let request = outbound_request(&call.url, headers, body, input.timeout)?;
    let response = transport
        .send(request)
        .await
        .map_err(|source| StudioFailure::internal(source.to_string()))?;
    transcription::transcription_reply(&response)
}

fn outbound_request(
    url: &str,
    headers: HeaderMap,
    body: Vec<u8>,
    deadline: Duration,
) -> Result<OutboundRequest, StudioFailure> {
    let url = Url::parse(url).map_err(|source| StudioFailure::internal(source.to_string()))?;
    Ok(OutboundRequest {
        method: Method::POST,
        url,
        query: Vec::new(),
        headers,
        body: RequestBody::Json(body),
        deadline,
    })
}

fn to_json<T>(value: &T) -> Result<Json, StudioFailure>
where
    T: Serialize + ?Sized,
{
    let encoded = serde_json::to_value(value)
        .map_err(|source| StudioFailure::internal(source.to_string()))?;
    serde_json::from_value(encoded).map_err(|source| StudioFailure::internal(source.to_string()))
}

fn to_wire<T, S>(value: &S) -> Result<T, StudioFailure>
where
    T: DeserializeOwned,
    S: Serialize + ?Sized,
{
    let encoded = serde_json::to_value(value)
        .map_err(|source| StudioFailure::internal(source.to_string()))?;
    serde_json::from_value(encoded).map_err(|source| StudioFailure::internal(source.to_string()))
}
