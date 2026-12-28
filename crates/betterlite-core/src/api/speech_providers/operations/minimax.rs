use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::minimax_speech::error::MinimaxSpeechError;
use betterlite_openai::minimax_speech::params::{VoiceInput, map_openai_params};
use betterlite_openai::minimax_speech::reply::{SpeechReply, decode_speech_reply};
use betterlite_openai::minimax_speech::request::{
    get_complete_url, speech_request_body, validate_environment,
};
use betterlite_openai::openai_base_config::{Headers, Object};
use betterlite_openai::speech::result::SpeechTransport;
use http::HeaderMap;
use http::header::AUTHORIZATION;
use secrecy::ExposeSecret;

use super::{
    ProviderSpeechOperations, call_base, call_key, extra_headers, json_request, lookup,
    provider_error, submit, transport,
};
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::SpeechOperation;
use crate::api::speech_call::service::SPEECH_BODY_LIMIT;

pub(super) async fn send<T>(
    operations: &ProviderSpeechOperations<'_, T>,
    operation: &SpeechOperation<'_>,
) -> Result<BinaryContent, SpeechCallError>
where
    T: SpeechTransport,
{
    let payload = request_body(operation)?;
    let auth = authenticate(operations, operation).await?;
    let base = call_base(operation);
    let fallback = if base.is_none() {
        lookup(operations.secrets, &["MINIMAX_API_BASE"]).await?
    } else {
        None
    };
    let url = get_complete_url(base, fallback.as_ref().map(ExposeSecret::expose_secret));
    let request = json_request(operation.timeout_seconds, &url, auth, &payload)?;
    let reply = submit(operations.transport, request, &operation.provider).await?;
    let audio = decode_speech_reply(&SpeechReply {
        status: reply.status,
        headers: &reply.headers,
        body: &reply.body,
    })
    .map_err(|error| failure(&error))?;
    let status = audio.status;
    let headers = audio.headers.clone();
    let body = audio.content(SPEECH_BODY_LIMIT).await?;
    Ok(BinaryContent {
        status,
        headers,
        body,
    })
}

async fn authenticate<T>(
    operations: &ProviderSpeechOperations<'_, T>,
    operation: &SpeechOperation<'_>,
) -> Result<HeaderMap, SpeechCallError>
where
    T: Sync,
{
    let explicit = call_key(operation);
    let global = operations
        .settings
        .api_key
        .as_ref()
        .filter(|key| !key.expose_secret().is_empty());
    let environment = if explicit.as_ref().or(global).is_none() {
        lookup(operations.secrets, &["MINIMAX_API_KEY"]).await?
    } else {
        None
    };
    let auth = validate_environment(
        &Headers::new(),
        explicit.as_ref(),
        global,
        environment.as_ref(),
    )
    .map_err(|error| failure(&error))?;
    let mut headers = extra_headers(operation.extra_headers.as_ref())?;
    headers.extend(transport::header_map(&auth.into_iter().collect())?);
    if let Some(bearer) = headers.get_mut(AUTHORIZATION) {
        bearer.set_sensitive(true);
    }
    Ok(headers)
}

fn request_body(operation: &SpeechOperation<'_>) -> Result<Object, SpeechCallError> {
    let params = &operation.optional_params;
    let unmapped = match &operation.voice {
        Some(SpeechVoice::Name(name)) => {
            return Ok(speech_request_body(
                &operation.model,
                &operation.input,
                name,
                params,
            ));
        }
        Some(SpeechVoice::Options(fields)) => Some(VoiceInput::Fields(fields)),
        None => None,
    };
    let mapped = map_openai_params(unmapped.as_ref(), params).map_err(|error| failure(&error))?;
    Ok(speech_request_body(
        &operation.model,
        &operation.input,
        &mapped.voice,
        &mapped.params,
    ))
}

fn failure(error: &MinimaxSpeechError) -> SpeechCallError {
    let message = error.to_string();
    match error.status_code() {
        Some(status) => provider_error(status, message),
        None => SpeechCallError::Sdk {
            class: "ValueError",
            message,
        },
    }
}
