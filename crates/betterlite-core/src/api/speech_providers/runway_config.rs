use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::openai_base_config::Object;

use crate::api::runway::speech::mapping::map_openai_params;
use crate::api::speech_call::operations::{SpeechConfigOperation, SpeechMappingOptions};

// RunwayML's mapping holds no settings: the operation reads its names at the call
#[derive(Debug, Clone, Copy, Default)]
pub struct RunwaySpeechMapping;

impl SpeechConfigOperation for RunwaySpeechMapping {
    fn map_openai_params(
        &self,
        _model: &str,
        _optional_params: Object,
        options: &SpeechMappingOptions,
    ) -> (Option<SpeechVoice>, Object) {
        map_openai_params(options.voice.as_ref())
    }
}
