use std::collections::BTreeMap;

use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag;
use betterlite_core::api::speech_providers::live_reads::{
    AudioProvider, CallValues, provider_answers,
};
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

use super::super::support::pre_post_env;
use super::ServerTranscription;
use super::error::{DispatchFailure, dispatch_encode, lookup_failure};

pub(super) async fn openai(
    server: &ServerTranscription<'_>,
    operation: OpenAiTranscription<'_>,
) -> Result<TranscriptionAnswer, DispatchFailure> {
    if !server.model.starts_with("hosted_vllm/") {
        return Err(DispatchFailure::Unsupported);
    }
    // get_llm_provider filled the call's key and base, so the handler reads no HOSTED_VLLM name of its own
    let config = HostedVllmTranscription {
        api_key: resolved_api_key(None, &BTreeMap::<String, String>::new()),
    };
    post(server, &config, &operation.input, "hosted_vllm").await
}

pub(super) async fn native(
    server: &ServerTranscription<'_>,
    operation: InjectedTranscription<'_>,
) -> Result<TranscriptionAnswer, DispatchFailure> {
    let Some(provider) = native_provider(operation.config) else {
        return Err(DispatchFailure::Unsupported);
    };
    let input = &operation.input;
    let call = CallValues {
        api_key: input.api_key,
        api_base: input.api_base,
        settings_keys: [None, None],
        explicit_region: false,
    };
    let answers = provider_answers(provider, &call, &server.state.shared.live_secrets)
        .await
        .map_err(|source| lookup_failure(&source))?;
    let providers = SpeechProviderSettings::load(&answers);
    match provider {
        AudioProvider::ElevenLabsTranscription => {
            let config = ElevenLabsTranscription {
                api_key: providers.elevenlabs_api_key,
                api_base: providers.elevenlabs_api_base,
            };
            post(server, &config, input, "elevenlabs").await
        }
        AudioProvider::Deepgram => {
            let config = DeepgramTranscription {
                settings: providers.deepgram,
            };
            post(server, &config, input, "deepgram").await
        }
        AudioProvider::ElevenLabsSpeech
        | AudioProvider::Soniox
        | AudioProvider::AwsPolly
        | AudioProvider::MinimaxSpeech => Err(DispatchFailure::Unsupported),
    }
}

// the native configs this route serves, named by the provider whose key and base names their call reads
const fn native_provider(config: Option<AudioTranscriptionConfigTag>) -> Option<AudioProvider> {
    match config {
        Some(AudioTranscriptionConfigTag::ElevenLabs) => {
            Some(AudioProvider::ElevenLabsTranscription)
        }
        Some(AudioTranscriptionConfigTag::Deepgram) => Some(AudioProvider::Deepgram),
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
        | None => None,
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
