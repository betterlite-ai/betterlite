use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::GenericError;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;

use super::AudioExecutor;
use crate::api::audio_routes::calls::AudioCallType;
use crate::app::inference::attempt_logging::own_call::{OwnCall, OwnRoute};
use crate::state::ServerState;

impl AudioExecutor {
    pub(super) async fn setup(
        &self,
        server: &ServerState,
        request: &mut GenericRequest,
        call_type: AudioCallType,
        start: DateTime<FixedOffset>,
    ) -> Result<((ChatDeployment, bool), Option<OwnCall>, LoggingState), GenericError> {
        let route = match call_type {
            AudioCallType::Speech => OwnRoute::Speech,
            AudioCallType::Transcription => OwnRoute::Transcription,
        };
        if route == OwnRoute::Transcription && request.logging.is_none() {
            self.handoff.stamp_checksum(&mut request.args);
        }
        let opening = self.own.open_unhanded(&self.state, request, route, start);
        let opened = opening.await?;
        let picked = match self.resolve(request, call_type).await {
            Ok(resolved) => resolved,
            Err(error) => {
                if let Some((call, state)) = opened {
                    Box::pin(call.failed_call(state, &error, self.clock.now())).await;
                }
                return Err(error);
            }
        };
        let (exits, logging) = match opened {
            Some((call, state)) => (Some(call), state),
            // the caller's logging object logs this attempt, so the handlers write onto a state nothing logs
            None => {
                let redactor = &server.executor.redactor;
                let model = &picked.0.litellm_model;
                let blank =
                    logging_state(redactor, &request.call_type, model, "", &IndexMap::new());
                let unlogged = blank.map_err(|error| plain_error(&error.to_string()))?;
                (None, unlogged)
            }
        };
        Ok((picked, exits, logging))
    }
}
