use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::minimax_speech::params::{VoiceInput, map_openai_params};
use betterlite_openai::openai_base_config::Object;

use crate::api::speech_call::operations::{SpeechConfigOperation, SpeechMappingOptions};

pub(super) struct MinimaxConfig;

impl SpeechConfigOperation for MinimaxConfig {
    fn map_openai_params(
        &self,
        _model: &str,
        optional_params: Object,
        options: &SpeechMappingOptions,
    ) -> (Option<SpeechVoice>, Object) {
        let voice = options.voice.as_ref().map(|selected| match selected {
            SpeechVoice::Name(name) => VoiceInput::Text(name),
            SpeechVoice::Options(fields) => VoiceInput::Fields(fields),
        });
        match map_openai_params(voice.as_ref(), &optional_params) {
            Ok(mapped) => (Some(SpeechVoice::Name(mapped.voice)), mapped.params),
            // This trait cannot return errors. An absent mapped voice lets the send report the invalid option.
            Err(_) => (None, optional_params),
        }
    }
}
