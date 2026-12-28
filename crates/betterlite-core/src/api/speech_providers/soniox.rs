use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag;
use betterlite_http::client_kind::ClientKind;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Headers;

use crate::api::transcription_call::call::SuppliedClientKind;

pub const DEFAULT_CONFIG: AudioTranscriptionConfigTag = AudioTranscriptionConfigTag::Soniox;

#[derive(Clone, Copy)]
pub struct HandlerCall<'call> {
    pub atranscription: Option<&'call Json>,
    pub client: Option<SuppliedClientKind>,
    pub headers: Option<&'call Headers>,
    pub config: Option<AudioTranscriptionConfigTag>,
    pub max_retries: u32,
}
pub struct HandlerPlan {
    pub asynchronous: bool,
    pub client: Option<SuppliedClientKind>,
    pub headers: Headers,
    pub config: AudioTranscriptionConfigTag,
    pub max_retries: u32,
}
impl HandlerPlan {
    #[must_use]
    pub const fn client_kind(&self) -> Option<ClientKind> {
        match self.client {
            Some(SuppliedClientKind::HttpHandler) => Some(ClientKind::Sync),
            Some(SuppliedClientKind::AsyncHttpHandler) => Some(ClientKind::Asynchronous),
            Some(
                SuppliedClientKind::OpenAi
                | SuppliedClientKind::AsyncOpenAi
                | SuppliedClientKind::AzureOpenAi
                | SuppliedClientKind::AsyncAzureOpenAi,
            )
            | None => None,
        }
    }
}

#[must_use]
pub fn plan(call: HandlerCall<'_>) -> HandlerPlan {
    let asynchronous = matches!(call.atranscription, Some(Json::Bool(true)));
    let client = match call.client {
        Some(SuppliedClientKind::HttpHandler) if !asynchronous => call.client,
        Some(SuppliedClientKind::AsyncHttpHandler) if asynchronous => call.client,
        Some(
            SuppliedClientKind::OpenAi
            | SuppliedClientKind::AsyncOpenAi
            | SuppliedClientKind::AzureOpenAi
            | SuppliedClientKind::AsyncAzureOpenAi
            | SuppliedClientKind::HttpHandler
            | SuppliedClientKind::AsyncHttpHandler,
        )
        | None => None,
    };
    HandlerPlan {
        asynchronous,
        client,
        headers: call.headers.cloned().unwrap_or_default(),
        config: call.config.unwrap_or(DEFAULT_CONFIG),
        max_retries: call.max_retries,
    }
}
