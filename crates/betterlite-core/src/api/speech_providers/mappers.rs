use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::error::MapperError;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_openai::openai_base_config::Object;
use serde_json::Value;

use crate::api::deepgram::transcription::request as deepgram;
use crate::api::elevenlabs::transcription::mapping as elevenlabs;
use crate::api::riva::records as riva;
use crate::api::soniox::records::params as soniox;

// The OpenAI Whisper config the hosted_vllm transcription inherits names these five params.
const HOSTED_VLLM_SUPPORTED: [&str; 5] = [
    "language",
    "prompt",
    "response_format",
    "temperature",
    "timestamp_granularities",
];

fn names(supported: &[&str]) -> Vec<String> {
    supported.iter().map(|name| (*name).to_owned()).collect()
}

// Params is a BTreeMap<String, JsonValue>; a provider leaf reads the same JSON as a serde object
fn object_of(params: &Params) -> Result<Object, MapperError> {
    match serde_json::to_value(params).map_err(mapper_error)? {
        Value::Object(fields) => Ok(fields),
        other => Err(MapperError {
            status_code: 400,
            message: format!("the params must be a JSON object, got {other}"),
        }),
    }
}

fn params_of(object: Object) -> Result<Params, MapperError> {
    serde_json::from_value(Value::Object(object)).map_err(mapper_error)
}

fn mapper_error(source: serde_json::Error) -> MapperError {
    MapperError {
        status_code: 400,
        message: source.to_string(),
    }
}

// ElevenLabs: language becomes language_code and temperature is copied.
#[derive(Debug, Clone, Copy, Default)]
pub struct ElevenLabsParamsMapper;

impl OptionalParamsMapper for ElevenLabsParamsMapper {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        names(&elevenlabs::SUPPORTED_OPENAI_PARAMS)
    }

    fn map_openai_params(
        &self,
        non_default_params: &Params,
        optional_params: Params,
        _model: &str,
        _drop_params: bool,
    ) -> Result<Params, MapperError> {
        let non_default = object_of(non_default_params)?;
        let mut mapped = object_of(&optional_params)?;
        elevenlabs::map_openai_params(&non_default, &mut mapped);
        params_of(mapped)
    }
}

// Deepgram copies the one supported name and keeps the options it was handed.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeepgramParamsMapper;

impl OptionalParamsMapper for DeepgramParamsMapper {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        names(&deepgram::SUPPORTED_OPENAI_PARAMS)
    }

    fn map_openai_params(
        &self,
        non_default_params: &Params,
        optional_params: Params,
        _model: &str,
        _drop_params: bool,
    ) -> Result<Params, MapperError> {
        let non_default = object_of(non_default_params)?;
        let mapped = deepgram::map_openai_params(&non_default, object_of(&optional_params)?);
        params_of(mapped)
    }
}

// Soniox merges language into language_hints, copies response_format and the passthrough names.
#[derive(Debug, Clone, Copy, Default)]
pub struct SonioxParamsMapper;

impl OptionalParamsMapper for SonioxParamsMapper {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        names(&crate::api::soniox::records::SUPPORTED_OPENAI_PARAMS)
    }

    fn map_openai_params(
        &self,
        non_default_params: &Params,
        optional_params: Params,
        _model: &str,
        _drop_params: bool,
    ) -> Result<Params, MapperError> {
        let non_default = object_of(non_default_params)?;
        let mut mapped = object_of(&optional_params)?;
        soniox::map_openai_params(&non_default, &mut mapped).map_err(|source| MapperError {
            status_code: 400,
            message: source.to_string(),
        })?;
        params_of(mapped)
    }
}

// Riva maps language to language_code and timestamp granularities to the word-offset flag.
#[derive(Debug, Clone, Copy, Default)]
pub struct RivaParamsMapper;

impl OptionalParamsMapper for RivaParamsMapper {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        names(&riva::SUPPORTED_OPENAI_PARAMS)
    }

    fn map_openai_params(
        &self,
        non_default_params: &Params,
        optional_params: Params,
        _model: &str,
        _drop_params: bool,
    ) -> Result<Params, MapperError> {
        let non_default = object_of(non_default_params)?;
        let mapped =
            riva::options::map_openai_params(&non_default).map_err(|source| MapperError {
                status_code: 400,
                message: source.to_string(),
            })?;
        let mut options = object_of(&optional_params)?;
        options.extend(mapped);
        params_of(options)
    }
}

// The hosted_vllm config inherits the OpenAI Whisper mapping: the five supported names are copied as sent.
#[derive(Debug, Clone, Copy, Default)]
pub struct HostedVllmParamsMapper;

impl OptionalParamsMapper for HostedVllmParamsMapper {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        names(&HOSTED_VLLM_SUPPORTED)
    }

    fn map_openai_params(
        &self,
        non_default_params: &Params,
        optional_params: Params,
        _model: &str,
        _drop_params: bool,
    ) -> Result<Params, MapperError> {
        let mut mapped = optional_params;
        for (name, value) in non_default_params {
            if HOSTED_VLLM_SUPPORTED.contains(&name.as_str()) {
                mapped.insert(name.clone(), value.clone());
            }
        }
        Ok(mapped)
    }
}

// Every provider config this composition serves, selected by the config tag the plan chose.
#[derive(Debug, Clone, Copy, Default)]
pub struct SpeechProviderMappers {
    pub elevenlabs: ElevenLabsParamsMapper,
    pub deepgram: DeepgramParamsMapper,
    pub soniox: SonioxParamsMapper,
    pub riva: RivaParamsMapper,
    pub hosted_vllm: HostedVllmParamsMapper,
}

impl SpeechProviderMappers {
    #[must_use]
    pub fn select(
        &self,
        provider: &str,
        config: Option<AudioTranscriptionConfigTag>,
    ) -> Option<&dyn OptionalParamsMapper> {
        match config {
            Some(AudioTranscriptionConfigTag::ElevenLabs) => Some(&self.elevenlabs),
            Some(AudioTranscriptionConfigTag::Deepgram) => Some(&self.deepgram),
            Some(AudioTranscriptionConfigTag::Soniox) => Some(&self.soniox),
            Some(AudioTranscriptionConfigTag::NvidiaRiva) => Some(&self.riva),
            Some(AudioTranscriptionConfigTag::HostedVLLM) => Some(&self.hosted_vllm),
            Some(
                AudioTranscriptionConfigTag::AzureSpeech
                | AudioTranscriptionConfigTag::XAI
                | AudioTranscriptionConfigTag::OpenAIGPT
                | AudioTranscriptionConfigTag::OpenAIWhisper
                | AudioTranscriptionConfigTag::IBMWatsonX
                | AudioTranscriptionConfigTag::OVHCloud
                | AudioTranscriptionConfigTag::Scaleway
                | AudioTranscriptionConfigTag::Mistral
                | AudioTranscriptionConfigTag::VertexGemini
                | AudioTranscriptionConfigTag::VertexAI
                | AudioTranscriptionConfigTag::Gemini
                | AudioTranscriptionConfigTag::EdenAI,
            )
            | None => match provider {
                "elevenlabs" => Some(&self.elevenlabs),
                "deepgram" => Some(&self.deepgram),
                "soniox" => Some(&self.soniox),
                "nvidia_riva" => Some(&self.riva),
                "hosted_vllm" => Some(&self.hosted_vllm),
                _other => None,
            },
        }
    }
}
