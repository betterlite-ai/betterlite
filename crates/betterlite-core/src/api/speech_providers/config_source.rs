use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag;

use crate::api::polly::speech::config::PollySpeechConfig;
use crate::api::speech_call::operations::{SpeechConfigOperation, SpeechConfigSource};
use crate::api::speech_providers::elevenlabs::ElevenLabsSpeechConfig;
use crate::api::speech_providers::minimax_config::MinimaxSpeechConfig;
use crate::api::speech_providers::runway_config::RunwaySpeechMapping;

pub struct SpeechProviderConfigs {
    pub elevenlabs: ElevenLabsSpeechConfig,
    pub polly: PollySpeechConfig,
    pub minimax: MinimaxSpeechConfig,
    pub runway: RunwaySpeechMapping,
}
impl Default for SpeechProviderConfigs {
    fn default() -> Self {
        Self {
            elevenlabs: ElevenLabsSpeechConfig,
            polly: PollySpeechConfig,
            minimax: MinimaxSpeechConfig,
            runway: RunwaySpeechMapping,
        }
    }
}
impl SpeechConfigSource for SpeechProviderConfigs {
    fn is_lyria_model(&self, _model: &str) -> bool {
        false
    }
    fn config(&self, tag: TextToSpeechConfigTag) -> Option<&dyn SpeechConfigOperation> {
        match tag {
            TextToSpeechConfigTag::ElevenLabs => Some(&self.elevenlabs),
            TextToSpeechConfigTag::AWSPolly => Some(&self.polly),
            TextToSpeechConfigTag::Minimax => Some(&self.minimax),
            TextToSpeechConfigTag::RunwayML => Some(&self.runway),
            TextToSpeechConfigTag::AzureAVA
            | TextToSpeechConfigTag::VertexAILyria
            | TextToSpeechConfigTag::VertexAI
            | TextToSpeechConfigTag::Mistral
            | TextToSpeechConfigTag::EdenAI => None,
        }
    }
}
