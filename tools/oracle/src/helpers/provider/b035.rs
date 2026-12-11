use std::collections::BTreeMap;
use std::fmt::Display;

use betterlite_config::sections::studio_identity::DEFAULT_API_BASE as STUDIO_API_BASE;
use betterlite_config::sections::studio_identity::Settings as StudioSettings;
use betterlite_core::api::studio_bindings::StudioBindingError;
use betterlite_core::api::studio_bindings::image::{
    ImageEditRequest, ImageGenerationRequest, StudioImageEdit as _, StudioImageGeneration as _,
};
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::api::transcription_contract::AudioTranscriptionData;
use betterlite_openai::openai_base_config::Object as RequestObject;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_prompts::arguments::json::Object as ImageObject;
use betterlite_provider::studio_dispatch::native::image::GeminiImages;
use betterlite_provider::studio_dispatch::native::transcription::{
    GeminiTranscription, TranscriptionCall, TranscriptionRequest,
};
use betterlite_vertex::studio_image_generation::settings::DEFAULT_API_BASE;
use betterlite_vertex::studio_image_generation::settings::Settings as ImageSettings;
use betterlite_vertex::studio_interactions::credentials::RequestHeaders;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};

mod tests;

// The three Studio call families B035 renders: image generation, image edit and transcription.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(super) enum Input {
    ImageGeneration(GenerationCase),
    ImageEdit(EditCase),
    Transcription(TranscriptionCase),
}

#[derive(Debug, Deserialize)]
pub(super) struct GenerationCase {
    #[serde(default)]
    environment: Environment,
    model: String,
    prompt: String,
    #[serde(default)]
    options: Value,
    api_key: Option<String>,
    api_base: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct EditCase {
    #[serde(default)]
    environment: Environment,
    model: String,
    prompt: Option<String>,
    image: String,
    #[serde(default)]
    options: Value,
    api_key: Option<String>,
    api_base: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct TranscriptionCase {
    #[serde(default)]
    environment: Environment,
    model: String,
    filename: String,
    content_type: String,
    audio: String,
    #[serde(default)]
    options: Value,
    api_key: Option<String>,
    api_base: Option<String>,
}

// The environment the case hands LiteLLM, spelled with the variable names LiteLLM reads.
#[derive(Debug, Default, Deserialize)]
pub(super) struct Environment {
    google_api_key: Option<String>,
    gemini_api_key: Option<String>,
    gemini_api_base: Option<String>,
}

pub(super) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::ImageGeneration(case) => generation(case),
            Input::ImageEdit(case) => edit_image(case),
            Input::Transcription(case) => transcribe(case),
        }
    }
}

fn generation(case: &GenerationCase) -> HelperResult {
    let adapter = GeminiImages {
        settings: image_settings(&case.environment),
    };
    let request = ImageGenerationRequest {
        model: case.model.clone(),
        prompt: case.prompt.clone(),
        optional_params: image_params(&case.options)?,
        api_key: case.api_key.as_deref().map(SecretString::from),
        api_base: case.api_base.clone(),
        image_size_support: None,
    };
    let call = adapter.generate(&request).map_err(value_error)?;
    let body = serde_json::from_slice(&call.body).map_err(|error| config_error(&error))?;
    Ok(json!({ "url": call.url, "headers": call.headers, "body": body }))
}

fn edit_image(case: &EditCase) -> HelperResult {
    let adapter = GeminiImages {
        settings: image_settings(&case.environment),
    };
    let request = ImageEditRequest {
        model: case.model.clone(),
        prompt: case.prompt.clone(),
        images: vec![hex::decode(&case.image).map_err(|error| config_error(&error))?],
        optional_params: image_params(&case.options)?,
        api_key: case.api_key.as_deref().map(SecretString::from),
        api_base: case.api_base.clone(),
    };
    let call = adapter.edit(&request).map_err(value_error)?;
    let body = serde_json::from_slice(&call.body).map_err(|error| config_error(&error))?;
    Ok(json!({ "url": call.url, "headers": call.headers, "body": body }))
}

fn transcribe(case: &TranscriptionCase) -> HelperResult {
    let adapter = GeminiTranscription {
        settings: studio_settings(&case.environment),
    };
    let audio = ProcessedAudioFile {
        file_content: hex::decode(&case.audio).map_err(|error| config_error(&error))?,
        filename: case.filename.clone(),
        content_type: case.content_type.clone(),
    };
    let non_default = request_params(&case.options)?;
    let optional = RequestObject::new();
    let caller = IndexMap::new();
    let api_key = case.api_key.as_deref().map(SecretString::from);
    let request = TranscriptionRequest {
        model: &case.model,
        audio: &audio,
        non_default_params: &non_default,
        optional_params: &optional,
        caller_headers: &caller,
        api_key: api_key.as_ref(),
        api_base: case.api_base.as_deref(),
    };
    let call = adapter
        .prepare(&request)
        .map_err(|error| config_error(&error))?;
    let body = body_of(&call)?;
    Ok(json!({ "url": call.url, "headers": rendered_headers(&call.headers), "body": body }))
}

fn body_of(call: &TranscriptionCall) -> Result<Value, Box<HelperError>> {
    let AudioTranscriptionData::Object(object) = &call.data.data else {
        return Err(config_error(
            &"the transcription request is not a JSON object",
        ));
    };
    serde_json::to_value(object).map_err(|error| config_error(&error))
}

// The wire headers of a Studio request, with each secret exposed as the text the request carries.
fn rendered_headers(headers: &RequestHeaders) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
        .collect()
}

fn image_settings(environment: &Environment) -> ImageSettings {
    ImageSettings {
        gemini_api_key: environment
            .gemini_api_key
            .as_deref()
            .filter(|key| !key.is_empty())
            .map(SecretString::from),
        api_base: environment
            .gemini_api_base
            .as_deref()
            .filter(|base| !base.is_empty())
            .map_or_else(|| String::from(DEFAULT_API_BASE), str::to_owned),
    }
}

// Studio transcription reads GOOGLE_API_KEY first, then GEMINI_API_KEY, and GEMINI_API_BASE before the default
fn studio_settings(environment: &Environment) -> StudioSettings {
    StudioSettings {
        environment_key: environment
            .google_api_key
            .as_deref()
            .filter(|key| !key.is_empty())
            .or_else(|| {
                environment
                    .gemini_api_key
                    .as_deref()
                    .filter(|key| !key.is_empty())
            })
            .map(SecretString::from),
        generic_api_key: None,
        api_base: environment
            .gemini_api_base
            .as_deref()
            .filter(|base| !base.is_empty())
            .map_or_else(|| String::from(STUDIO_API_BASE), str::to_owned),
    }
}

fn image_params(options: &Value) -> Result<ImageObject, Box<HelperError>> {
    if options.is_null() {
        return Ok(ImageObject::new());
    }
    serde_json::from_value(options.clone()).map_err(|error| config_error(&error))
}

fn request_params(options: &Value) -> Result<RequestObject, Box<HelperError>> {
    if options.is_null() {
        return Ok(RequestObject::new());
    }
    serde_json::from_value(options.clone()).map_err(|error| config_error(&error))
}

// LiteLLM's image validation raises this plain ValueError when the Studio key is absent.
fn value_error(error: StudioBindingError) -> Box<HelperError> {
    Box::new(HelperError {
        class: String::from("ValueError"),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}

fn config_error(error: &dyn Display) -> Box<HelperError> {
    Box::new(HelperError {
        class: String::from("ConfigError"),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}
