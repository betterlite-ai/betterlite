use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag;

use super::minimax_config::MinimaxConfig;
use super::runway_config::RunwayConfig;
use crate::api::polly::speech::config::PollySpeechConfig;
use crate::api::speech_call::operations::{SpeechConfigOperation, SpeechConfigSource};
use crate::api::speech_providers::elevenlabs::ElevenLabsSpeechConfig;

pub struct SpeechProviderConfigs {
    pub elevenlabs: ElevenLabsSpeechConfig,
    pub polly: PollySpeechConfig,
}
impl Default for SpeechProviderConfigs {
    fn default() -> Self {
        Self {
            elevenlabs: ElevenLabsSpeechConfig,
            polly: PollySpeechConfig,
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
            TextToSpeechConfigTag::RunwayML => Some(&RunwayConfig),
            TextToSpeechConfigTag::Minimax => Some(&MinimaxConfig),
            TextToSpeechConfigTag::AzureAVA
            | TextToSpeechConfigTag::VertexAILyria
            | TextToSpeechConfigTag::VertexAI
            | TextToSpeechConfigTag::Mistral
            | TextToSpeechConfigTag::EdenAI => None,
        }
    }
}
