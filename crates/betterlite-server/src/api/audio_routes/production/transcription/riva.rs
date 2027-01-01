use std::collections::BTreeMap;
use std::sync::PoisonError;

use betterlite_config::types::Config;
use betterlite_core::api::riva::call::{RivaCall, transcribe as riva_transcribe};
use betterlite_core::api::transcription_call::dispatch::{
    TranscriptionAnswer, TranscriptionProviderReply,
};
use betterlite_core::api::transcription_call::target::InjectedTranscription;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_pyhost::blocking_work::WorkTracker;
use betterlite_pyhost::host::{HostConfig, PythonHost};

use super::super::support::pre_post_env;
use super::ServerTranscription;
use super::error::{DispatchFailure, host_failure, riva_failure};

pub(super) async fn riva(
    server: &ServerTranscription<'_>,
    operation: InjectedTranscription<'_>,
) -> Result<TranscriptionAnswer, DispatchFailure> {
    let input = &operation.input;
    let (api_base, api_key) =
        Config::riva_dispatch_settings(&BTreeMap::new(), input.api_base, input.api_key);
    let host = PythonHost::start(&HostConfig::default()).map_err(|source| host_failure(&source))?;
    let tracker = WorkTracker::default();
    let call = RivaCall {
        model: input.model,
        input: input.input,
        file: input.file,
        optional_params: &input.optional_params,
        atranscription: input.atranscription,
        timeout: input.timeout,
        api_base: api_base.as_deref(),
        api_key: api_key.as_ref(),
    };
    let mut lent = server.lent()?;
    let env = pre_post_env(server.state);
    let mut log = LogContext {
        state: &mut lent,
        env: &env,
    };
    let transcribed = riva_transcribe(&host, &tracker, input.timeout, &call, &mut log).await;
    *server
        .logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = lent;
    let reply = transcribed.map_err(|source| riva_failure(&source))?;
    let projected = TranscriptionProviderReply {
        response: reply.response,
        provider_headers: reply.provider_headers,
    };
    Ok(TranscriptionAnswer::Reply(Box::new(projected)))
}
