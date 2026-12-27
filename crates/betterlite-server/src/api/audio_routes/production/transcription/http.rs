use std::collections::BTreeMap;

use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag;
use betterlite_core::api::speech_providers::live_reads::AudioProvider;
use betterlite_core::api::speech_providers::settings::SpeechProviderSettings;
use betterlite_core::api::transcription_call::dispatch::{
    TranscriptionAnswer, TranscriptionProviderReply,
};
use betterlite_core::api::transcription_call::target::{
    InjectedTranscription, OpenAiTranscription, TranscriptionInput,
};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::decisions::Json;
use betterlite_openai::hosted_vllm_media::resolved_api_key;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::transcription::call::{TranscriptionCall, TranscriptionRequest};
use betterlite_openai::transcription::client::TranscriptionConnection;
use betterlite_openai::transcription::reply::TranscriptionReply;
use betterlite_provider::api::transcription_contract::AudioFile as ProviderAudioFile;
use betterlite_provider::api::transcription_http::config::{
    Headers as HttpHeaders, TranscriptionHttpConfig,
};
use betterlite_provider::api::transcription_http::error::TranscriptionHttpError;
use betterlite_provider::api::transcription_http::reply::TranscriptionReply as HttpReply;
use betterlite_provider::api::transcription_http::{
    TranscriptionCall as HttpCall, TranscriptionDeps, audio_transcriptions,
};
use betterlite_provider::dispatch::deepgram::DeepgramTranscription;
use betterlite_provider::dispatch::elevenlabs::ElevenLabsTranscription;
use betterlite_provider::dispatch::hosted_vllm::HostedVllmTranscription;
use secrecy::ExposeSecret;

use super::super::openai::run_transcription;
use super::super::support::pre_post_env;
use super::ServerTranscription;
use super::error::{DispatchFailure, dispatch_encode};
use crate::api::audio_routes::calls::AudioFailure;

pub(super) async fn openai(
    server: &ServerTranscription<'_>,
    operation: OpenAiTranscription<'_>,
) -> Result<TranscriptionAnswer, DispatchFailure> {
    if server.model.starts_with("groq/") {
        return sdk_transcription(server, operation).await;
    }
    if !server.model.starts_with("hosted_vllm/") {
        return Err(DispatchFailure::Unsupported);
    }
    let config = HostedVllmTranscription {
        api_key: resolved_api_key(None, &BTreeMap::new()),
    };
    post(server, &config, &operation.input, "hosted_vllm").await
}

async fn sdk_transcription(
    server: &ServerTranscription<'_>,
    operation: OpenAiTranscription<'_>,
) -> Result<TranscriptionAnswer, DispatchFailure> {
    let input = operation.input;
    let request = TranscriptionRequest {
        model: input.model,
        family: operation.family,
        optional_params: input.optional_params_map(),
        atranscription: input.atranscription,
    };
    let exchange = TranscriptionCall {
        input: input.input.to_owned(),
        file: input.file,
        connection: TranscriptionConnection {
            api_key: input.api_key.cloned(),
            environment_api_key: None,
            api_base: input.api_base.map(str::to_owned),
            timeout: input.timeout,
            max_retries: input.max_retries,
            shared_session: input.shared_session.cloned(),
        },
        boundary: input.boundary,
    };
    run_transcription(&server.state.executor, &exchange, &request)
        .await
        .map(sdk_answer)
        .map_err(sdk_failure)
}

fn sdk_answer(mut reply: TranscriptionReply) -> TranscriptionAnswer {
    // LiteLLM declares usage on every reply and copies nullable metadata from the SDK dump.
    let extra = &mut reply.response.extra;
    extra
        .entry(String::from("usage"))
        .or_insert_with(Default::default);
    if let Json::Object(dump) = &reply.original_response {
        for field in ["language", "task", "duration", "words", "segments"] {
            if let Some(Json::Null) = dump.get(field) {
                extra
                    .entry(field.to_owned())
                    .or_insert_with(Default::default);
            }
        }
    }
    TranscriptionAnswer::Reply(Box::new(TranscriptionProviderReply {
        response: reply.response,
        provider_headers: reply.provider_headers,
    }))
}

fn sdk_failure(error: AudioFailure) -> DispatchFailure {
    match error {
        AudioFailure::Proxy(exception) | AudioFailure::Other(exception) => {
            DispatchFailure::Provider {
                status: exception.code.parse().ok(),
                message: exception.message,
            }
        }
        AudioFailure::Http(http) => DispatchFailure::Provider {
            status: Some(http.status),
            message: http.detail,
        },
    }
}

pub(super) async fn native(
    server: &ServerTranscription<'_>,
    operation: InjectedTranscription<'_>,
) -> Result<TranscriptionAnswer, DispatchFailure> {
    let input = &operation.input;
    match operation.config {
        Some(AudioTranscriptionConfigTag::ElevenLabs) => {
            let provider = AudioProvider::ElevenLabsTranscription;
            let answers = server.answers(provider, input).await?;
            let settings = SpeechProviderSettings::load(&answers);
            let config = ElevenLabsTranscription {
                api_key: settings.elevenlabs_api_key,
                api_base: settings.elevenlabs_api_base,
            };
            post(server, &config, input, "elevenlabs").await
        }
        Some(AudioTranscriptionConfigTag::Deepgram) => {
            let answers = server.answers(AudioProvider::Deepgram, input).await?;
            let config = DeepgramTranscription {
                settings: SpeechProviderSettings::load(&answers).deepgram,
            };
            post(server, &config, input, "deepgram").await
        }
        Some(
            AudioTranscriptionConfigTag::AzureSpeech
            | AudioTranscriptionConfigTag::XAI
            | AudioTranscriptionConfigTag::OpenAIGPT
            | AudioTranscriptionConfigTag::OpenAIWhisper
            | AudioTranscriptionConfigTag::HostedVLLM
            | AudioTranscriptionConfigTag::IBMWatsonX
            | AudioTranscriptionConfigTag::OVHCloud
            | AudioTranscriptionConfigTag::Scaleway
            | AudioTranscriptionConfigTag::Mistral
            | AudioTranscriptionConfigTag::NvidiaRiva
            | AudioTranscriptionConfigTag::Soniox
            | AudioTranscriptionConfigTag::VertexGemini
            | AudioTranscriptionConfigTag::VertexAI
            | AudioTranscriptionConfigTag::Gemini
            | AudioTranscriptionConfigTag::EdenAI,
        )
        | None => Err(DispatchFailure::Unsupported),
    }
}

async fn post<C>(
    server: &ServerTranscription<'_>,
    config: &C,
    input: &TranscriptionInput<'_>,
    provider: &str,
) -> Result<TranscriptionAnswer, DispatchFailure>
where
    C: TranscriptionHttpConfig,
{
    let (optional, litellm) = params(input)?;
    let headers = HttpHeaders::new();
    let audio = ProviderAudioFile {
        filename: &input.file.filename,
        content: &input.file.file_content,
        content_type: &input.file.content_type,
    };
    let call = HttpCall {
        model: input.model,
        audio_file: audio,
        optional_params: &optional,
        litellm_params: &litellm,
        api_key: input.api_key.map(ExposeSecret::expose_secret),
        api_base: input.api_base,
        custom_llm_provider: provider,
        headers: Some(&headers),
        atranscription: Json::Bool(input.atranscription),
        timeout: Some(input.timeout),
        max_retries: input.max_retries,
        shared_session: input.shared_session,
    };
    let deps = TranscriptionDeps {
        config: Some(config),
        source: server,
        supplied: None,
    };
    let mut logging = super::logging(server, input.model)?;
    let env = pre_post_env(server.state);
    let mut log = LogContext {
        state: &mut logging,
        env: &env,
    };
    audio_transcriptions(&deps, &call, &mut log)
        .await
        .map_err(http_failure)
        .map(reply_answer)
}

pub(super) fn params(input: &TranscriptionInput<'_>) -> Result<(Object, Object), DispatchFailure> {
    let encoded_optional =
        serde_json::to_value(&input.optional_params).map_err(|source| dispatch_encode(&source))?;
    let optional: Object =
        serde_json::from_value(encoded_optional).map_err(|source| dispatch_encode(&source))?;
    let encoded_litellm =
        serde_json::to_value(&input.litellm_params).map_err(|source| dispatch_encode(&source))?;
    let litellm: Object =
        serde_json::from_value(encoded_litellm).map_err(|source| dispatch_encode(&source))?;
    Ok((optional, litellm))
}

pub(super) fn http_failure(error: TranscriptionHttpError) -> DispatchFailure {
    if let TranscriptionHttpError::Provider(source) = error {
        return DispatchFailure::Http(source);
    }
    DispatchFailure::Provider {
        status: None,
        message: error.to_string(),
    }
}

pub(super) fn reply_answer(reply: HttpReply) -> TranscriptionAnswer {
    let projected = TranscriptionProviderReply {
        response: reply.response,
        provider_headers: reply.provider_headers,
    };
    TranscriptionAnswer::Reply(Box::new(projected))
}
