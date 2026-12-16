use crate::api::image_input_options::mime::mime_for_image_type;
use betterlite_http::client_kind::ClientKind;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::api::audio_file_input::decoder::AudioDecodeLimits;
use betterlite_openai::api::speech_chat_bridge::media_type::sniff_speech_audio;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::speech::client::SuppliedClient;
use betterlite_openai::speech::request::SpeechOptions;
use betterlite_tokenizer::image::header::image_type;
use secrecy::SecretString;
use std::time::Duration;

pub mod image_media;
mod tests;

pub struct SpeechInput<'call> {
    pub model: &'call str,
    pub input: &'call str,
    pub voice: Option<&'call SpeechVoice>,
    pub options: &'call SpeechOptions,
    pub api_key: Option<&'call SecretString>,
    pub client: Option<&'call SuppliedClient>,
    pub timeout: Duration,
    pub aspeech: bool,
}

pub struct SpeechCall<'call, Params> {
    pub model: &'call str,
    pub input: &'call str,
    pub voice: Option<&'call str>,
    pub options: &'call SpeechOptions,
    pub litellm_params: Params,
    pub provider: ProviderId,
    pub client: Option<&'call SuppliedClient>,
    pub timeout: Duration,
    pub mode: ClientKind,
}

impl<'call> SpeechInput<'call> {
    // Vertex authenticates with its own credentials, even when the caller supplied an OpenAI client.
    #[must_use]
    pub fn dispatch<Params>(&self, litellm_params: Params) -> SpeechCall<'call, Params> {
        let mode = if self.aspeech {
            ClientKind::Asynchronous
        } else {
            ClientKind::Sync
        };
        SpeechCall {
            model: self.model,
            input: self.input,
            voice: voice_name(self.voice),
            options: self.options,
            litellm_params,
            provider: ProviderId::VertexAi,
            client: None,
            timeout: self.timeout,
            mode,
        }
    }
}

fn voice_name(voice: Option<&SpeechVoice>) -> Option<&str> {
    match voice? {
        SpeechVoice::Name(name) => Some(name.as_str()),
        SpeechVoice::Options(fields) => fields.get("name")?.as_str(),
    }
}

pub const SNIFF_AUDIO: fn(&[u8]) -> Option<String> =
    |bytes| sniff_speech_audio(bytes, &AudioDecodeLimits::default()).map(str::to_owned);

pub const IMAGE_MIME: fn(&[u8]) -> &'static str = |bytes| mime_for_image_type(image_type(bytes));
