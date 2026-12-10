use crate::provider::Adapter;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpeechProviders;

impl Adapter for SpeechProviders {
    const NAME: &'static str = "speech_providers";

    // the five speech and transcription families this composition serves
    fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "elevenlabs" | "deepgram" | "aws_polly" | "nvidia_riva" | "soniox" => Some(Self),
            _other => None,
        }
    }
}
