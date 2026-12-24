use std::str;
use std::time::Duration;

use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_core::api::studio_bindings::error::StudioBindingError;
use betterlite_core::api::studio_bindings::headers::header_map;
use betterlite_core::api::studio_bindings::image::NativeImageCall;
use betterlite_error::facts::ProviderErrorFacts;
use betterlite_error::vertex_errors::map_vertex_exception;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::api::transcription_contract::TranscriptionResponse;
use betterlite_openai::image_generation::reply::ImageGenerationReply;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use http::Method;
use http::header::HeaderMap;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;

use self::transcription::audio_body;

mod edit_image;
mod image;
mod transcription;

// A failed Studio media call, as the mounted route answers it: the status and the carried text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudioFailure {
    pub status: u16,
    pub message: String,
}

impl StudioFailure {
    // LiteLLM wraps a locally raised failure, a missing key or an unparsable body included, as a 500.
    const fn internal(message: String) -> Self {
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

    fn binding(error: &StudioBindingError) -> Self {
        let status = match error {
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

pub struct StudioImageEditInput<'request> {
    pub model: &'request str,
    // litellm.aimage_edit takes the prompt as a positional argument, and an empty one appends no part
    pub prompt: Option<&'request str>,
    pub images: Vec<Vec<u8>>,
    pub optional_params: &'request IndexMap<String, Json>,
    pub api_key: Option<&'request SecretString>,
    pub api_base: Option<&'request str>,
    pub created: i64,
    pub timeout: Duration,
}

// A generation or edit input builds its own provider call and reply, so the route pipeline is shared.
pub trait StudioImageOperation {
    fn image_call(
        &self,
        settings: &VertexDispatchSettings,
    ) -> Result<NativeImageCall, StudioFailure>;

    fn image_reply(
        &self,
        response: &UpstreamResponse,
    ) -> Result<ImageGenerationReply, StudioFailure>;
}

// B1350's generation call and B1351's edit call share one pipeline: build the call, send it, project the reply.
pub async fn image_answer<Transport, Operation>(
    transport: &Transport,
    settings: &VertexDispatchSettings,
    input: &Operation,
    timeout: Duration,
) -> Result<(ImageGenerationReply, Json), StudioFailure>
where
    Transport: TranscriptionTransport,
    Operation: StudioImageOperation + Send + Sync,
{
    let call = input.image_call(settings)?;
    let response = send_call(transport, &call.url, &call.headers, call.body, timeout).await?;
    let reply = input.image_reply(&response)?;
    let mut body = to_wire(&reply)?;
    // The proxy omits the chat token aliases that the SDK keeps for image cost calculation.
    if let Json::Object(fields) = &mut body
        && let Some(Json::Object(usage)) = fields.get_mut("usage")
    {
        for alias in [
            "prompt_tokens",
            "prompt_tokens_details",
            "completion_tokens",
            "completion_tokens_details",
        ] {
            usage.shift_remove(alias);
        }
    }
    Ok((reply, body))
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
    Transport: TranscriptionTransport,
{
    let call = transcription::transcription_call(settings, input)?;
    let body = audio_body(&call)?;
    send_call(transport, &call.url, &call.headers, body, input.timeout)
        .await
        .and_then(|response| transcription::transcription_reply(&response))
}

async fn send_call<'header, Transport, Headers>(
    transport: &Transport,
    url: &str,
    headers: Headers,
    body: Vec<u8>,
    deadline: Duration,
) -> Result<UpstreamResponse, StudioFailure>
where
    Transport: TranscriptionTransport,
    Headers: IntoIterator<Item = (&'header String, &'header SecretString)>,
{
    let request = outbound_request(
        url,
        header_map(headers).map_err(|error| StudioFailure::binding(&error))?,
        body,
        deadline,
    )?;
    transport
        .send(request)
        .await
        .map_err(|source| StudioFailure::internal(source.to_string()))
}

fn outbound_request(
    url: &str,
    headers: HeaderMap,
    body: Vec<u8>,
    deadline: Duration,
) -> Result<OutboundRequest, StudioFailure> {
    let parsed = Url::parse(url).map_err(|source| StudioFailure::internal(source.to_string()))?;
    Ok(OutboundRequest {
        method: Method::POST,
        url: parsed,
        query: Vec::new(),
        headers,
        body: RequestBody::Json(body),
        deadline,
    })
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
