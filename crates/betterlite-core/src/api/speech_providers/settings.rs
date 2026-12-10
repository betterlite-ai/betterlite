use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::types::{GeneralSettings, LiteLlmParams};
use betterlite_openai::hosted_vllm_media::{resolved_api_base, resolved_api_key};
use secrecy::SecretString;

use crate::api::deepgram::transcription::request::DeepgramTranscriptionConfig;

// What each provider owner resolves from the environment once per loaded configuration.
pub struct SpeechProviderSettings {
    pub elevenlabs_api_key: Option<SecretString>,
    pub elevenlabs_api_base: String,
    pub deepgram: DeepgramTranscriptionConfig,
    pub soniox_api_key: Option<SecretString>,
    pub soniox_api_base: String,
    pub hosted_vllm_api_base: Option<String>,
    pub hosted_vllm_api_key: String,
}

impl SpeechProviderSettings {
    // Every key default belongs to the provider that reads it: elevenlabs, deepgram, soniox or hosted_vllm.
    #[must_use]
    pub fn load(lookup: &dyn EnvironmentLookup) -> Self {
        let (elevenlabs_api_key, elevenlabs_api_base) =
            LiteLlmParams::elevenlabs_speech_settings(lookup);
        let (soniox_api_key, soniox_api_base) = GeneralSettings::soniox_record_settings(lookup);
        Self {
            elevenlabs_api_key,
            elevenlabs_api_base,
            deepgram: DeepgramTranscriptionConfig::from_environment(lookup),
            soniox_api_key,
            soniox_api_base,
            hosted_vllm_api_base: resolved_api_base(None, lookup),
            hosted_vllm_api_key: resolved_api_key(None, lookup),
        }
    }
}
