use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag;

use crate::api::polly::speech::config::PollySpeechConfig;
use crate::api::speech_call::operations::{SpeechConfigOperation, SpeechConfigSource};
use crate::api::speech_providers::elevenlabs::ElevenLabsSpeechConfig;

// The text-to-speech configs this composition serves; every other tag belongs to another provider owner.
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
    // The Lyria catalog answer belongs to the vertex owner, which keeps its own source
    fn is_lyria_model(&self, _model: &str) -> bool {
        false
    }

    fn config(&self, tag: TextToSpeechConfigTag) -> Option<&dyn SpeechConfigOperation> {
        match tag {
            TextToSpeechConfigTag::ElevenLabs => Some(&self.elevenlabs),
            TextToSpeechConfigTag::AWSPolly => Some(&self.polly),
            TextToSpeechConfigTag::AzureAVA
            | TextToSpeechConfigTag::RunwayML
            | TextToSpeechConfigTag::VertexAILyria
            | TextToSpeechConfigTag::VertexAI
            | TextToSpeechConfigTag::Minimax
            | TextToSpeechConfigTag::Mistral
            | TextToSpeechConfigTag::EdenAI => None,
        }
    }
}
