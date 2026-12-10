use std::fmt::Display;

use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::error::MapperError;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_openai::openai_base_config::Object;
use serde_json::Value;

use crate::api::deepgram::transcription::request as deepgram;
use crate::api::elevenlabs::transcription::mapping as elevenlabs;
use crate::api::riva::records as riva;
use crate::api::soniox::records::SUPPORTED_OPENAI_PARAMS as SONIOX_SUPPORTED;
use crate::api::soniox::records::params as soniox;

// The OpenAI Whisper config the hosted_vllm transcription inherits names these five params.
const HOSTED_VLLM_SUPPORTED: [&str; 5] = [
    "language",
    "prompt",
    "response_format",
    "temperature",
    "timestamp_granularities",
];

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

fn mapper_error(source: serde_json::Error) -> MapperError {
    MapperError {
        status_code: 400,
        message: source.to_string(),
    }
}

// A leaf's refusal is a caller error, whichever module's RecordsError it came from
fn records_error<E: Display>(source: &E) -> MapperError {
    MapperError {
        status_code: 400,
        message: source.to_string(),
    }
}

// The provider family behind a mapper: the names it supports and how it rewrites them.
#[derive(Debug, Clone, Copy)]
enum Family {
    ElevenLabs,
    Deepgram,
    Soniox,
    Riva,
    HostedVllm,
}

impl Family {
    const fn supported(self) -> &'static [&'static str] {
        match self {
            Self::ElevenLabs => &elevenlabs::SUPPORTED_OPENAI_PARAMS,
            Self::Deepgram => &deepgram::SUPPORTED_OPENAI_PARAMS,
            Self::Soniox => &SONIOX_SUPPORTED,
            Self::Riva => &riva::SUPPORTED_OPENAI_PARAMS,
            Self::HostedVllm => &HOSTED_VLLM_SUPPORTED,
        }
    }
}

// One mapper for every family: the param conversion lives here once and the family only maps names.
#[derive(Debug, Clone, Copy)]
pub struct SpeechProviderMapper {
    family: Family,
}

impl OptionalParamsMapper for SpeechProviderMapper {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        self.family
            .supported()
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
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
        match self.family {
            Family::ElevenLabs => elevenlabs::map_openai_params(&non_default, &mut mapped),
            Family::Deepgram => mapped = deepgram::map_openai_params(&non_default, mapped),
            Family::Soniox => {
                soniox::map_openai_params(&non_default, &mut mapped)
                    .map_err(|source| records_error(&source))?;
            }
            Family::Riva => {
                let options = riva::options::map_openai_params(&non_default)
                    .map_err(|source| records_error(&source))?;
                mapped.extend(options);
            }
            Family::HostedVllm => {
                for (name, value) in &non_default {
                    if HOSTED_VLLM_SUPPORTED.contains(&name.as_str()) {
                        mapped.insert(name.clone(), value.clone());
                    }
                }
            }
        }
        serde_json::from_value(Value::Object(mapped)).map_err(mapper_error)
    }
}

// Every provider config this composition serves, selected by the config tag the plan chose.
#[derive(Debug, Clone, Copy)]
pub struct SpeechProviderMappers {
    pub elevenlabs: SpeechProviderMapper,
    pub deepgram: SpeechProviderMapper,
    pub soniox: SpeechProviderMapper,
    pub riva: SpeechProviderMapper,
    pub hosted_vllm: SpeechProviderMapper,
}

impl Default for SpeechProviderMappers {
    fn default() -> Self {
        Self {
            elevenlabs: SpeechProviderMapper {
                family: Family::ElevenLabs,
            },
            deepgram: SpeechProviderMapper {
                family: Family::Deepgram,
            },
            soniox: SpeechProviderMapper {
                family: Family::Soniox,
            },
            riva: SpeechProviderMapper {
                family: Family::Riva,
            },
            hosted_vllm: SpeechProviderMapper {
                family: Family::HostedVllm,
            },
        }
    }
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
