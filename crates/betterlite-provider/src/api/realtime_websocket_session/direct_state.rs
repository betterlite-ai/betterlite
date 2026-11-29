use std::error::Error as StdError;

use betterlite_config::api::realtime_session_state::LoggedEventTypes;
use betterlite_core::api::realtime_backend_relay::source::RealtimeFailureDispatch;
use betterlite_core::api::realtime_backend_transport::protocol::{
    ClientHandle, ClientSlot, client_wants_beta,
};
use betterlite_core::api::realtime_connect::ConnectionArgs;
use betterlite_core::api::realtime_contracts::transport::RealtimeBackend;
use betterlite_core::api::realtime_session_state::{ConnectionSetup, RealtimeStreaming};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::RealtimeLoggingPorts;
use super::error::RealtimeSessionError;
use super::plan::SessionPlan;

// Everything one direct session's state takes besides its dialed backend, kept together so the builder stays below the line limit
pub(super) struct DirectParts {
    pub(super) plan: SessionPlan,
    pub(super) args: ConnectionArgs,
    pub(super) client: ClientHandle,
    pub(super) sender: Box<dyn RealtimeBackend>,
    pub(super) logging: RealtimeLoggingPorts,
    pub(super) logged_event_types: LoggedEventTypes,
}

impl DirectParts {
    // B1006's state takes the plan's normalizer and beta flags, and the direct handlers always send a litellm_metadata object
    pub(super) fn into_state(self) -> (RealtimeStreaming, Box<dyn RealtimeFailureDispatch>) {
        let Self {
            plan,
            mut args,
            client,
            sender,
            logging,
            logged_event_types,
        } = self;
        let RealtimeLoggingPorts {
            logging: logging_port,
            worker,
            failure,
        } = logging;
        let wants_beta = client_wants_beta(&client.scope);
        let metadata = args.litellm_metadata.take().unwrap_or_default();
        let state = RealtimeStreaming::new(ConnectionSetup {
            client: Some(Box::new(ClientSlot { handle: client })),
            backend: Some(sender),
            logging: Some(logging_port),
            logging_worker: worker,
            provider_config: None,
            event_normalizer: plan.event_normalizer,
            logged_real_time_event_types: logged_event_types,
            model: args.model,
            user_api_key_dict: args.user_api_key_dict,
            request_data: Some(IndexMap::from([(
                String::from("litellm_metadata"),
                Json::Object(metadata),
            )])),
            force_transcription_model: plan.force_transcription_model,
            client_wants_beta: wants_beta,
            backend_uses_beta_protocol: plan.backend_uses_beta_protocol,
        });
        (state, failure)
    }
}

// The context-manager exit closes the backend socket on every path, after the relay and its own close already ran
pub(super) async fn close_backend(
    state: &mut RealtimeStreaming,
) -> Result<(), RealtimeSessionError> {
    match state.backend.take() {
        Some(mut backend) => backend.close().await.map_err(RealtimeSessionError::Client),
        None => Ok(()),
    }
}

// The close failure replaces whatever the body was returning, the way a Python finally close does
pub(super) fn settle_relay<RelayError>(
    relayed: Result<(), RelayError>,
    closed: Result<(), RealtimeSessionError>,
) -> Result<(), RealtimeSessionError>
where
    RelayError: StdError + Send + Sync + 'static,
{
    match (relayed, closed) {
        (Ok(()), Ok(())) => Ok(()),
        (_, Err(error)) => Err(error),
        (Err(error), Ok(())) => Err(RealtimeSessionError::Session(Box::new(error))),
    }
}
