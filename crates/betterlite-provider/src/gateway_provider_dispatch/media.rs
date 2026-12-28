use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag;
use betterlite_context::media_config_selection::image_generation::ImageGenerationConfigTag;
use betterlite_models::decisions::Json;
use betterlite_openai::api::audio_file_input::{AudioFile, AuthorizedAudioFiles};
use betterlite_openai::edenai_image::{self, EdenAiImageError, ImagePlan};
use betterlite_openai::edenai_transcription::{self, EdenAiTranscriptionError, TransformInput};
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::transcription::config::map_openai_params;
use indexmap::IndexMap;
use std::time::Duration;
use thiserror::Error;
use url::Url;

use crate::api::transcription_http::error::TranscriptionHttpError;
use crate::api::transcription_http::ordered_request;
use crate::api::transcription_http::wire::TranscriptionRequest;

pub struct ImageRequest {
    pub plan: ImagePlan,
    pub body: Object,
}

pub fn image_request(
    tag: &ImageGenerationConfigTag,
    input: &edenai_image::PlanInput<'_>,
    prompt: &str,
    given: &Object,
    options: &Object,
) -> Option<Result<ImageRequest, EdenAiImageError>> {
    if !matches!(tag, ImageGenerationConfigTag::EdenAi) {
        return None;
    }
    Some(edenai_image::plan(input).map(|plan| {
        let mapped = edenai_image::map_openai_params(given, options);
        let body = edenai_image::request_body(input.model, prompt, &mapped);
        ImageRequest { plan, body }
    }))
}

#[must_use]
pub fn transcription_params(
    tag: AudioTranscriptionConfigTag,
    given: &IndexMap<String, Json>,
) -> Option<IndexMap<String, Json>> {
    if tag != AudioTranscriptionConfigTag::EdenAI {
        return None;
    }
    Some(map_openai_params(edenai_transcription::FAMILY, given))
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
    input: &edenai_transcription::PlanInput<'_>,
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
