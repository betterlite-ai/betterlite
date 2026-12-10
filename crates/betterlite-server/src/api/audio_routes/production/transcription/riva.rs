use betterlite_config::types::Config;
use betterlite_core::api::riva::call::{RivaCall, transcribe as riva_transcribe};
use betterlite_core::api::transcription_call::dispatch::{
    TranscriptionAnswer, TranscriptionProviderReply,
};
use betterlite_core::api::transcription_call::target::InjectedTranscription;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::openai_base_config::Object;
use betterlite_pyhost::blocking_work::WorkTracker;
use betterlite_pyhost::host::{HostConfig, PythonHost};

use super::super::support::pre_post_env;
use super::ServerTranscription;
use super::error::{DispatchFailure, dispatch_encode, host_failure, riva_failure};

// The Riva SDK runs on the embedded interpreter, with the endpoint and key from the config loader.
pub(super) async fn riva(
    server: &ServerTranscription<'_>,
    operation: InjectedTranscription<'_>,
) -> Result<TranscriptionAnswer, DispatchFailure> {
    let input = &operation.input;
    let encoded = serde_json::to_value(&input.optional_params).map_err(dispatch_encode)?;
    let optional: Object = serde_json::from_value(encoded).map_err(dispatch_encode)?;
    let (api_base, api_key) =
        Config::riva_dispatch_settings(server.environment, input.api_base, input.api_key);
    let host = PythonHost::start(&HostConfig::default()).map_err(host_failure)?;
    let tracker = WorkTracker::default();
    let call = RivaCall {
        model: input.model,
        input: input.input,
        file: input.file,
        optional_params: &optional,
        atranscription: input.atranscription,
        timeout: input.timeout,
        api_base: api_base.as_deref(),
        api_key: api_key.as_ref(),
    };
    let mut logging = super::logging(server, input.model)?;
    let env = pre_post_env(server.state);
    let mut log = LogContext {
        state: &mut logging,
        env: &env,
    };
    let reply = riva_transcribe(&host, &tracker, input.timeout, &call, &mut log)
        .await
        .map_err(riva_failure)?;
    let reply = TranscriptionProviderReply {
        response: reply.response,
        provider_headers: reply.provider_headers,
    };
    Ok(TranscriptionAnswer::Reply(Box::new(reply)))
}
