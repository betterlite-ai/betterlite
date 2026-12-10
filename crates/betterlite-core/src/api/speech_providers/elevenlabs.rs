use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::openai_base_config::Object;

use crate::api::elevenlabs::speech::mapping::{self, QUERY_PARAMS_KEY};
use crate::api::speech_call::operations::{SpeechConfigOperation, SpeechMappingOptions};

// B1545's mapping, with the query params the branch cannot see carried on the mapped options.
#[derive(Debug, Clone, Copy, Default)]
pub struct ElevenLabsSpeechConfig;

impl SpeechConfigOperation for ElevenLabsSpeechConfig {
    fn map_openai_params(
        &self,
        _model: &str,
        optional_params: Object,
        options: &SpeechMappingOptions,
    ) -> (Option<SpeechVoice>, Object) {
        let mut params = optional_params.clone();
        let mut kwargs = options.kwargs.clone();
        let Ok(mapped) =
            mapping::map_openai_params(&mut params, options.voice.as_ref(), &mut kwargs)
        else {
            return (options.voice.clone(), optional_params);
        };
        let mut mapped_params = mapped.params;
        if let Some(query) = kwargs.get(QUERY_PARAMS_KEY) {
            mapped_params.insert(QUERY_PARAMS_KEY.to_owned(), query.clone());
        }
        (Some(SpeechVoice::Name(mapped.voice_id)), mapped_params)
    }
}
