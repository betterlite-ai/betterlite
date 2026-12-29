use crate::api::transcription_http::reply::TranscriptionReply;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::call_helpers::headers::{AdditionalHeaders, set_provider_response_headers};
use betterlite_models::decisions::Json;
use betterlite_openai::api::audio_file_input::{AudioFile, AuthorizedAudioFiles};
use betterlite_openai::edenai_image::media::PlanInput;
use betterlite_openai::edenai_transcription::{self, EdenAiTranscriptionError, TransformInput};
use betterlite_openai::files::stream::flatten_headers;
use indexmap::IndexMap;
use std::time::Duration;
use thiserror::Error;
use url::Url;

use crate::api::transcription_http::error::TranscriptionHttpError;
use crate::api::transcription_http::ordered_request;
use crate::api::transcription_http::wire::TranscriptionRequest;

pub fn transcription_reply(
    raw: &UpstreamResponse,
) -> Result<TranscriptionReply, EdenAiTranscriptionError> {
    let content_type = raw
        .headers
        .get("content-type")
        .and_then(|value| value.to_str().ok());
    let mut decoded = edenai_transcription::transform_response(&raw.body, content_type)?;
    let extra = &mut decoded.response.extra;
    extra.entry("usage").or_insert_with(Default::default);
    let additional = if let Some(Json::Object(headers)) =
        decoded.hidden_params.shift_remove("additional_headers")
    {
        headers
    } else {
        AdditionalHeaders::new()
    };
    Ok(TranscriptionReply {
        response: decoded.response,
        provider_headers: set_provider_response_headers(
            &additional,
            &flatten_headers(&raw.headers),
        ),
    })
}

#[derive(Debug, Error)]
pub enum TranscriptionError {
    #[error(transparent)]
    Provider(#[from] EdenAiTranscriptionError),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    Http(#[from] TranscriptionHttpError),
}

pub fn transcription_request(
    input: &PlanInput<'_>,
    optional_params: &IndexMap<String, Json>,
    audio: AudioFile<'_>,
    files: &dyn AuthorizedAudioFiles,
    timeout: Option<Duration>,
) -> Result<TranscriptionRequest, TranscriptionError> {
    let plan = edenai_transcription::plan(input)?;
    let fields = TransformInput {
        model: input.model,
        optional_params,
    };
    let request = edenai_transcription::transform_request(&fields, audio, files)?;
    let url = Url::parse(&plan.url)?;
    Ok(ordered_request(
        url,
        plan.headers.into_iter().collect(),
        request,
        timeout,
    )?)
}
