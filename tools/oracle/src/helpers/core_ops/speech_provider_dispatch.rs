use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag;
use betterlite_core::api::speech_providers::soniox::{self, HandlerCall};
use betterlite_core::api::transcription_call::call::SuppliedClientKind;
use betterlite_http::client_kind::ClientKind;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Headers;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use serde::{Deserialize, Serialize};

use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

#[derive(Deserialize)]
pub(crate) struct Input {
    asynchronous: bool,
    client: Option<Client>,
    headers: Option<Headers>,
    config: Option<Config>,
    max_retries: u32,
}
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Client {
    HttpHandler,
    AsyncHttpHandler,
    OpenAi,
}
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Config {
    Soniox,
    Deepgram,
}
#[derive(Serialize)]
struct Output {
    asynchronous: bool,
    client: &'static str,
    headers: Headers,
    config: &'static str,
    max_retries: u32,
    pipeline_max_retries: Option<u32>,
}
pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Self::Input) -> HelperResult {
        let client = match input.client.as_ref() {
            Some(Client::HttpHandler) => Some(SuppliedClientKind::HttpHandler),
            Some(Client::AsyncHttpHandler) => Some(SuppliedClientKind::AsyncHttpHandler),
            Some(Client::OpenAi) | None => Some(SuppliedClientKind::OpenAi),
        };
        let config = input.config.map(|config| match config {
            Config::Soniox => AudioTranscriptionConfigTag::Soniox,
            Config::Deepgram => AudioTranscriptionConfigTag::Deepgram,
        });
        let async_true = Json::Bool(true);
        let plan = soniox::plan(HandlerCall {
            atranscription: input.asynchronous.then_some(&async_true),
            client,
            headers: input.headers.as_ref(),
            config,
            max_retries: input.max_retries,
        });
        serde_json::to_value(Output {
            asynchronous: plan.asynchronous,
            client: match plan.client_kind() {
                Some(ClientKind::Sync) => "sync",
                Some(ClientKind::Asynchronous) => "async",
                None => "none",
            },
            headers: plan.headers,
            config: config_name(plan.config),
            max_retries: plan.max_retries,
            pipeline_max_retries: None,
        })
        .or_value_error()
    }
}

const fn config_name(config: AudioTranscriptionConfigTag) -> &'static str {
    match config {
        AudioTranscriptionConfigTag::Soniox => "soniox",
        AudioTranscriptionConfigTag::Deepgram => "deepgram",
        AudioTranscriptionConfigTag::ElevenLabs => "elevenlabs",
        AudioTranscriptionConfigTag::AzureSpeech => "azure_speech",
        AudioTranscriptionConfigTag::XAI => "xai",
        AudioTranscriptionConfigTag::OpenAIGPT => "openai_gpt",
        AudioTranscriptionConfigTag::OpenAIWhisper => "openai_whisper",
        AudioTranscriptionConfigTag::HostedVLLM => "hosted_vllm",
        AudioTranscriptionConfigTag::IBMWatsonX => "ibm_watsonx",
        AudioTranscriptionConfigTag::OVHCloud => "ovh_cloud",
        AudioTranscriptionConfigTag::Scaleway => "scaleway",
        AudioTranscriptionConfigTag::Mistral => "mistral",
        AudioTranscriptionConfigTag::NvidiaRiva => "nvidia_riva",
        AudioTranscriptionConfigTag::VertexGemini => "vertex_gemini",
        AudioTranscriptionConfigTag::VertexAI => "vertex_ai",
        AudioTranscriptionConfigTag::Gemini => "gemini",
        AudioTranscriptionConfigTag::EdenAI => "eden_ai",
    }
}
