use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use betterlite_context::non_default_params::Params;
use betterlite_core::api::speech_providers::live_reads::{
    AudioProvider, CallValues, provider_answers,
};
use betterlite_core::api::transcription_call::target::TranscriptionInput;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::LoggingState;
use betterlite_provider::api::transcription_http::config::{ClientRequest, ClientSource};

use super::super::support::lend;
use super::ServerTranscription;
use super::error::DispatchFailure;

impl ServerTranscription<'_> {
    pub(super) async fn answers(
        &self,
        provider: AudioProvider,
        input: &TranscriptionInput<'_>,
    ) -> Result<BTreeMap<String, String>, DispatchFailure> {
        let call = CallValues {
            api_key: input.api_key,
            api_base: input.api_base,
            settings_keys: [None, None],
            explicit_region: false,
        };
        provider_answers(provider, &call, &self.state.shared.live_secrets)
            .await
            .map_err(|error| DispatchFailure::Provider {
                status: None,
                message: provider.lookup_failure(&call, &error),
            })
    }

    // a handler awaits with the call's state borrowed mutably, so the slot holds a blank state until the handler puts it back
    pub(super) fn lent(&self) -> Result<LoggingState, DispatchFailure> {
        lend(&self.state.executor.redactor, self.logging).map_err(|error| {
            DispatchFailure::Provider {
                status: None,
                message: error.to_string(),
            }
        })
    }
}

impl ClientSource for ServerTranscription<'_> {
    type Client = ProxiedClient;
    fn client(&self, _request: ClientRequest<'_>) -> Result<ProxiedClient, ClientError> {
        Ok(self.state.shared.client.clone())
    }
}

// the router's kwargs carry the caller's metadata, model_info and call id, and the service's update writes its kwargs back onto the state
pub(super) fn stamped_kwargs(
    logging: &Mutex<LoggingState>,
    params: &mut Params,
) -> Result<(), serde_json::Error> {
    let held = logging.lock().unwrap_or_else(PoisonError::into_inner);
    for name in ["litellm_call_id", "model_info", "metadata"] {
        if let Some(value) = held.litellm_params.get(name) {
            let kwarg = serde_json::to_value(value).and_then(serde_json::from_value)?;
            params.insert(name.to_owned(), kwarg);
        }
    }
    Ok(())
}
