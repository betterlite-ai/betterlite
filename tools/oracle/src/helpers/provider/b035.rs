use std::collections::BTreeMap;
use std::fmt::Display;

use betterlite_config::sections::studio_identity::DEFAULT_API_BASE as STUDIO_API_BASE;
use betterlite_config::sections::studio_identity::Settings as StudioSettings;
use betterlite_core::api::studio_bindings::error::StudioBindingError;
use betterlite_core::api::studio_bindings::image::{
    ImageEditRequest, ImageGenerationRequest, NativeImageCall, StudioImageEdit as _,
    StudioImageGeneration as _,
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
    let request = ImageGenerationRequest {
        model: case.model.clone(),
        prompt: case.prompt.clone(),
        optional_params: image_params(&case.options)?,
        api_key: case.api_key.as_deref().map(SecretString::from),
        api_base: case.api_base.clone(),
        image_size_support: None,
    };
    image_call(images(&case.environment).generate(&request))
}

fn edit_image(case: &EditCase) -> HelperResult {
    let image = hex::decode(&case.image).map_err(|error| studio_error("ConfigError", &error))?;
    let request = ImageEditRequest {
        model: case.model.clone(),
        prompt: case.prompt.clone(),
        images: vec![image],
        optional_params: image_params(&case.options)?,
        api_key: case.api_key.as_deref().map(SecretString::from),
        api_base: case.api_base.clone(),
    };
    image_call(images(&case.environment).edit(&request))
}

fn images(environment: &Environment) -> GeminiImages {
    GeminiImages {
        settings: image_settings(environment),
    }
}

// LiteLLM's image validation raises this plain ValueError when the Studio key is absent.
fn image_call(result: Result<NativeImageCall, StudioBindingError>) -> HelperResult {
    let call = result.map_err(|error| studio_error("ValueError", &error))?;
    let body: Value =
        serde_json::from_slice(&call.body).map_err(|error| studio_error("ConfigError", &error))?;
    let headers = rendered_headers(&call.headers);
    Ok(json!({ "url": call.url, "headers": headers, "body": body }))
}

fn transcribe(case: &TranscriptionCase) -> HelperResult {
    let adapter = GeminiTranscription {
        settings: studio_settings(&case.environment),
    };
    let audio = ProcessedAudioFile {
        file_content: hex::decode(&case.audio)
            .map_err(|error| studio_error("ConfigError", &error))?,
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
        .map_err(|error| studio_error("ConfigError", &error))?;
    let body = body_of(&call)?;
    Ok(json!({ "url": call.url, "headers": rendered_headers(&call.headers), "body": body }))
}

fn body_of(call: &TranscriptionCall) -> Result<Value, Box<HelperError>> {
    let AudioTranscriptionData::Object(object) = &call.data.data else {
        return Err(studio_error(
            "ConfigError",
            &"the transcription request is not a JSON object",
        ));
    };
    serde_json::to_value(object).map_err(|error| studio_error("ConfigError", &error))
}

// The wire headers of a Studio request, with each secret exposed as the text the request carries.
fn rendered_headers<'header, I>(headers: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (&'header String, &'header SecretString)>,
{
    headers
        .into_iter()
        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
        .collect()
}

fn secret_of(value: Option<&str>) -> Option<SecretString> {
    value
        .filter(|text| !text.is_empty())
        .map(SecretString::from)
}

fn environment_base(environment: &Environment, default_base: &str) -> String {
    environment
        .gemini_api_base
        .as_deref()
        .filter(|base| !base.is_empty())
        .map_or_else(|| String::from(default_base), str::to_owned)
}

fn image_settings(environment: &Environment) -> ImageSettings {
    ImageSettings {
        gemini_api_key: secret_of(environment.gemini_api_key.as_deref()),
        api_base: environment_base(environment, DEFAULT_API_BASE),
    }
}

// Studio transcription reads GOOGLE_API_KEY first, then GEMINI_API_KEY, and GEMINI_API_BASE before the default
fn studio_settings(environment: &Environment) -> StudioSettings {
    StudioSettings {
        environment_key: secret_of(environment.google_api_key.as_deref())
            .or_else(|| secret_of(environment.gemini_api_key.as_deref())),
        generic_api_key: None,
        api_base: environment_base(environment, STUDIO_API_BASE),
    }
}

fn image_params(options: &Value) -> Result<ImageObject, Box<HelperError>> {
    if options.is_null() {
        return Ok(ImageObject::new());
    }
    serde_json::from_value(options.clone()).map_err(|error| studio_error("ConfigError", &error))
}

fn request_params(options: &Value) -> Result<RequestObject, Box<HelperError>> {
    if options.is_null() {
        return Ok(RequestObject::new());
    }
    serde_json::from_value(options.clone()).map_err(|error| studio_error("ConfigError", &error))
}

fn studio_error(class: &str, error: &dyn Display) -> Box<HelperError> {
    Box::new(HelperError {
        class: String::from(class),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}
