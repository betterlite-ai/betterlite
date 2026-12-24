use std::collections::BTreeMap;

use betterlite_config::sections::speech_call::Settings;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::minimax_speech::error::{MISSING_API_KEY_MESSAGE, MinimaxSpeechError};
use betterlite_openai::minimax_speech::reply::{SpeechReply, decode_speech_reply};
use betterlite_openai::minimax_speech::request::{
    get_complete_url, speech_request_body, validate_environment,
};
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::speech::result::SpeechTransport;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use http::HeaderMap;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::live_reads::{
    AudioProvider, CallValues, MINIMAX_API_BASE_VARIABLE, MINIMAX_API_KEY_VARIABLE,
    provider_answers,
};
use super::transport;
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::SpeechOperation;
use crate::api::speech_call::service::SPEECH_BODY_LIMIT;

// text_to_speech_handler over MinimaxTextToSpeechConfig: the t2a request, then the audio decoded out of its JSON reply
pub(super) async fn speech<T>(
    operation: &SpeechOperation<'_>,
    transport: &T,
    settings: &Settings,
    secrets: &LiveSecrets,
) -> Result<BinaryContent, SpeechCallError>
where
    T: SpeechTransport,
{
    let request = request(operation, settings, secrets).await?;
    let reply = transport::buffered(transport::send(transport, request).await?).await?;
    let decoded = decode_speech_reply(&SpeechReply {
        status: reply.status,
        headers: &reply.headers,
        body: &reply.body,
    })
    .map_err(|source| failure(&source))?;
    let status = decoded.status;
    let headers = decoded.headers.clone();
    let body = decoded
        .content(SPEECH_BODY_LIMIT)
        .await
        .map_err(SpeechCallError::from)?;
    Ok(BinaryContent {
        status,
        headers,
        body,
    })
}

// validate_environment reads MINIMAX_API_KEY past `api_key or litellm.api_key`, then get_complete_url MINIMAX_API_BASE past the call's base
async fn request(
    operation: &SpeechOperation<'_>,
    settings: &Settings,
    secrets: &LiveSecrets,
) -> Result<OutboundRequest, SpeechCallError> {
    let explicit = transport::explicit_key(operation);
    let call_base = operation
        .litellm_params
        .get("api_base")
        .and_then(|value| value.as_str())
        .filter(|base| !base.is_empty());
    let global_key = settings
        .api_key
        .as_ref()
        .filter(|key| !key.expose_secret().is_empty());
    let call = CallValues {
        api_key: explicit.as_ref(),
        api_base: call_base,
        settings_keys: [global_key, None],
        explicit_region: false,
    };
    let answers = provider_answers(AudioProvider::MinimaxSpeech, &call, secrets)
        .await
        .map_err(|source| SpeechCallError::Internal {
            message: source.to_string(),
        })?;
    let headers = authenticated_headers(operation, [explicit.as_ref(), global_key], &answers)?;
    let environment_base = answers.get(MINIMAX_API_BASE_VARIABLE).map(String::as_str);
    let url = get_complete_url(call_base, environment_base);
    transport::request(
        operation.timeout_seconds,
        &url,
        headers,
        RequestBody::Json(body(operation)?),
    )
}

// validate_environment over the caller's extra_headers: the Bearer key and the JSON content type
fn authenticated_headers(
    operation: &SpeechOperation<'_>,
    [explicit, global_key]: [Option<&SecretString>; 2],
    answers: &BTreeMap<String, String>,
) -> Result<HeaderMap, SpeechCallError> {
    let environment_key = answers
        .get(MINIMAX_API_KEY_VARIABLE)
        .map(|key| SecretString::from(key.as_str()));
    let extra: Headers = transport::extra_headers(operation)?.into_iter().collect();
    let validated = validate_environment(&extra, explicit, global_key, environment_key.as_ref())
        .map_err(|source| failure(&source))?;
    let mut headers: IndexMap<String, String> = validated.into_iter().collect();
    // the handler lays the caller's extra_headers over the provider's own after validate_environment
    headers.extend(extra);
    transport::header_map(&headers)
}

// the mapped voice_id in optional_params names the voice; the handler's voice is its fallback
fn body(operation: &SpeechOperation<'_>) -> Result<Vec<u8>, SpeechCallError> {
    let voice = match &operation.voice {
        Some(SpeechVoice::Name(name)) => name.as_str(),
        Some(SpeechVoice::Options(_)) | None => "",
    };
    let body = speech_request_body(
        &operation.model,
        &operation.input,
        voice,
        &operation.optional_params,
    );
    serde_json::to_vec(&body).map_err(|source| SpeechCallError::Internal {
        message: source.to_string(),
    })
}

// LiteLLM raises the missing key as a ValueError and every other failure as a MinimaxException with its status
fn failure(error: &MinimaxSpeechError) -> SpeechCallError {
    let Some(status) = error.status_code() else {
        return SpeechCallError::Sdk {
            class: "ValueError",
            message: MISSING_API_KEY_MESSAGE.to_owned(),
        };
    };
    SpeechCallError::Provider {
        status,
        message: error.to_string(),
        error_type: None,
        param: None,
        code: None,
    }
}
