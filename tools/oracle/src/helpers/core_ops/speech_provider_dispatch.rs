use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag;
use betterlite_core::api::speech_providers::soniox::{self, HandlerCall};
use betterlite_core::api::transcription_call::call::SuppliedClientKind;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Headers;
use serde::Deserialize;
use serde_json::json;

use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

#[derive(Clone, Copy, Deserialize)]
pub(crate) struct Input {
    function: String,
    asynchronous: bool,
    client: Option<Client>,
    headers: Option<Headers>,
    config: Option<String>,
    max_retries: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Client {
    HttpHandler,
    AsyncHttpHandler,
    OpenAi,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let _ = &input.function;
        let client = match input.client {
            Some(Client::HttpHandler) => Some(SuppliedClientKind::HttpHandler),
            Some(Client::AsyncHttpHandler) => Some(SuppliedClientKind::AsyncHttpHandler),
            Some(Client::OpenAi) | None => Some(SuppliedClientKind::OpenAi),
        };
        let config = input.config.as_deref().and_then(|value| match value {
            "soniox" => Some(AudioTranscriptionConfigTag::Soniox),
            "deepgram" => Some(AudioTranscriptionConfigTag::Deepgram),
            _ => None,
        });
        let async_true = Json::Bool(true);
        let plan = soniox::plan(HandlerCall {
            atranscription: input.asynchronous.then_some(&async_true),
            client,
            headers: input.headers.as_ref(),
            config,
            max_retries: input.max_retries,
        });
        Ok(json!({
            "asynchronous": plan.asynchronous,
            "client": match plan.client_kind() {
                Some(betterlite_http::client_kind::ClientKind::Sync) => "sync",
                Some(betterlite_http::client_kind::ClientKind::Asynchronous) => "async",
                None => "none",
            },
            "headers": plan.headers,
            "config": if plan.config == AudioTranscriptionConfigTag::Soniox { "soniox" } else { "deepgram" },
            "max_retries": plan.max_retries,
            "pipeline_max_retries": null,
        }))
    }
}
