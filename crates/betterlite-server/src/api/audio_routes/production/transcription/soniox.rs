use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::soniox::pipeline::job::PipelineInput;
use betterlite_core::api::soniox::pipeline::{PipelineCall, SonioxPipeline};
use betterlite_core::api::soniox::records::response::SonioxTranscriptionResponse;
use betterlite_core::api::soniox::remote::transport::TokioSleeper;
use betterlite_core::api::speech_providers::live_reads::{
    AudioProvider, CallValues, provider_answers,
};
use betterlite_core::api::transcription_call::dispatch::{
    TranscriptionAnswer, TranscriptionProviderReply,
};
use betterlite_core::api::transcription_call::target::{InjectedTranscription, TranscriptionInput};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::call_helpers::headers::ProviderHeaderProjection;
use betterlite_openai::api::audio_file_input::{AudioFile, AudioTuple, TupleContent};
use betterlite_openai::api::transcription_contract::TranscriptionResponse;
use betterlite_openai::openai_base_config::Object;
use secrecy::ExposeSecret;
use uuid::Uuid;

use super::super::support::pre_post_env;
use super::ServerTranscription;
use super::error::{DispatchFailure, dispatch_encode, lookup_failure, soniox_failure};
use crate::api::audio_routes::upload::NoFiles;

pub(super) async fn soniox(
    server: &ServerTranscription<'_>,
    operation: InjectedTranscription<'_>,
) -> Result<TranscriptionAnswer, DispatchFailure> {
    let input = &operation.input;
    let encoded =
        serde_json::to_value(&input.optional_params).map_err(|source| dispatch_encode(&source))?;
    let optional: Object =
        serde_json::from_value(encoded).map_err(|source| dispatch_encode(&source))?;
    // the handler reads the key before it resolves the base, each past an unset or empty call value
    let reached = CallValues {
        api_key: input.api_key,
        api_base: input.api_base,
        settings_keys: [None, None],
        explicit_region: false,
    };
    let answers = provider_answers(
        AudioProvider::Soniox,
        &reached,
        &server.state.shared.live_secrets,
    )
    .await
    .map_err(|source| lookup_failure(&source))?;
    let call = PipelineCall {
        model: input.model,
        optional_params: &optional,
        headers: operation.headers.cloned().unwrap_or_default(),
        api_key: input.api_key.map(ExposeSecret::expose_secret),
        api_base: input.api_base,
        environment: &answers,
        timeout: input.timeout,
        atranscription: input.atranscription,
    };
    let response = transcribe(server, &call, input).await?;
    Ok(TranscriptionAnswer::Reply(Box::new(reply(response))))
}

async fn transcribe(
    server: &ServerTranscription<'_>,
    call: &PipelineCall<'_>,
    input: &TranscriptionInput<'_>,
) -> Result<SonioxTranscriptionResponse, DispatchFailure> {
    let sleeper = TokioSleeper;
    let pipeline = SonioxPipeline {
        provider: &server.state.shared.client,
        sleeper: &sleeper,
        audio_files: &NoFiles,
        limits: ApiLimits::default(),
        boundaries: || Uuid::new_v4().simple().to_string(),
    };
    let mut logging = super::logging(server, input.model)?;
    let env = pre_post_env(server.state);
    let mut log = LogContext {
        state: &mut logging,
        env: &env,
    };
    let mut response = SonioxTranscriptionResponse::default();
    let job = {
        let mut audio = AudioFile::Tuple(AudioTuple {
            filename: &input.file.filename,
            content: Some(TupleContent::Bytes(&input.file.file_content)),
        });
        let target = PipelineInput {
            audio_file: Some(&mut audio),
            response: &mut response,
            logger: &mut log,
        };
        pipeline.transcribe::<ProxiedClient>(call, target, None)
    };
    job.await.map_err(|source| soniox_failure(&source))?;
    Ok(response)
}

fn reply(response: SonioxTranscriptionResponse) -> TranscriptionProviderReply {
    TranscriptionProviderReply {
        response: TranscriptionResponse {
            text: response.text,
            extra: response.extra,
        },
        provider_headers: ProviderHeaderProjection::default(),
    }
}
