use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::minimax_speech::params::{VoiceInput, map_openai_params};
use betterlite_openai::openai_base_config::Object;

use crate::api::speech_call::operations::{SpeechConfigOperation, SpeechMappingOptions};

#[derive(Debug, Clone, Copy, Default)]
pub struct MinimaxSpeechConfig;

impl SpeechConfigOperation for MinimaxSpeechConfig {
    // the mapping has no error channel here; the route's number speed and named format are never the values it refuses
    fn map_openai_params(
        &self,
        _model: &str,
        optional_params: Object,
        options: &SpeechMappingOptions,
    ) -> (Option<SpeechVoice>, Object) {
        let voice = options.voice.as_ref().map(VoiceInput::from);
        let Ok(mapped) = map_openai_params(voice.as_ref(), &optional_params) else {
            return (options.voice.clone(), optional_params);
        };
        (Some(SpeechVoice::Name(mapped.voice)), mapped.params)
    }
}
