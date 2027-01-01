pub(super) mod callbacks;
pub(super) mod logging;
pub(super) mod plan;
mod tests;

use async_trait::async_trait;
use axum::Router;
use betterlite_core::api::responses_ws_auth::Failure;
use betterlite_error::error::ErrorClass;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingState;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use std::sync::{Arc, Mutex, PoisonError};

use super::{Call, transport};
use crate::app::inference::completion_target::targets::DeploymentPick;
use crate::app::inference::router_calls::realtime_executors::credential_order::load_credentials;
use crate::app::inference::router_calls::upload_handoff::UploadHandoff;
use crate::app::inference::router_calls::websocket_executors::{
    WebsocketAttempt, WebsocketHandoffs, take_state,
};
use crate::state::ServerState;

pub(crate) struct ResponsesAttempt {
    pub(super) server: Arc<ServerState>,
    pub(super) call: Call,
    pub(super) router: Router,
    pub(super) returned: Arc<Mutex<Option<Failure>>>,
}

#[async_trait]
impl WebsocketAttempt for ResponsesAttempt {
    const NAME: &'static str = "_aresponses_websocket";

    fn handoff(entries: &WebsocketHandoffs) -> &UploadHandoff<Self> {
        &entries.responses
    }

    async fn run(
        &self,
        mut args: RequestMap,
        picker: &dyn DeploymentPick,
        handle: &LoggingHandle,
    ) -> Result<(), ErrorClass> {
        load_credentials(&self.server, &mut args);
        let row = picker.pick(&args).map_err(|error| error.class)?;
        self.serve(&row, handle, &args).await
    }
}

impl ResponsesAttempt {
    async fn serve(
        &self,
        row: &ChatDeployment,
        handle: &LoggingHandle,
        args: &RequestMap,
    ) -> Result<(), ErrorClass> {
        let logging = take_state(&self.server, &row.litellm_model, Self::NAME, handle)?;
        let slot = &self.call.logging.slot;
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(StreamLoggingState {
            correlation: logging.correlation.own.clone(),
            logging,
        });
        let result = Box::pin(transport::dispatch(self, row, args)).await;
        let returned = slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(|| plain_error("Responses logging state was not returned"))?;
        handle.replace_state(returned.logging)?;
        *self.returned.lock().unwrap_or_else(PoisonError::into_inner) = result?;
        Ok(())
    }
}
