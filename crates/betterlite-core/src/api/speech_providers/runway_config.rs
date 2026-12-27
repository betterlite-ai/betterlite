use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::openai_base_config::Object;

use crate::api::runway::speech::mapping;
use crate::api::speech_call::operations::{SpeechConfigOperation, SpeechMappingOptions};

// Only mapping runs at config selection. Runway credentials belong to the live call.
pub(super) struct RunwayConfig;

impl SpeechConfigOperation for RunwayConfig {
    fn map_openai_params(
        &self,
        _model: &str,
        _optional_params: Object,
        options: &SpeechMappingOptions,
    ) -> (Option<SpeechVoice>, Object) {
        mapping::map_openai_params(options.voice.as_ref())
    }
}
