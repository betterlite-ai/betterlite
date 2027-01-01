pub(crate) mod error;
pub(crate) mod tests;

use std::sync::{Arc, Weak};

use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_logging::logging_privacy::callbacks::TRUSTED_FIELDS;
use betterlite_logging::logging_privacy::request::PrivacyRequest;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::types::Messages;
use betterlite_logging::logging_state::updates::update_messages;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::GenericError;
use chrono::{DateTime, FixedOffset};
use tokio::sync::OnceCell;

use self::error::OwnCallError;
use super::stamp_state;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;

// the exits compile their redaction patterns, so an owner builds them on its first call, once the logging wiring is installed
#[derive(Default)]
pub(crate) struct OwnCallLoggingSlot(OnceCell<Arc<OwnCallLogging>>);

// the calls that log on a state of their own, each with the call type its object logs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnRoute {
    ImageGeneration,
    Moderation,
    Speech,
    Transcription,
    Rerank,
    Completion,
    Responses,
}

// the exits of the logging object the @client wrapper builds for one call no caller handed one
pub(crate) struct OwnCall {
    pub(crate) logging: Arc<OwnCallLogging>,
    started: DateTime<FixedOffset>,
}

impl OwnRoute {
    fn route_type(self) -> RouteType {
        match self {
            Self::ImageGeneration => RouteType::ImageGeneration,
            Self::Moderation => RouteType::Moderation,
            Self::Speech => RouteType::Speech,
            Self::Transcription => RouteType::Transcription,
            Self::Rerank => RouteType::Rerank,
            Self::Completion => RouteType::Completion,
            Self::Responses => RouteType::Responses,
        }
    }

    // function_setup's messages branch for the call type; acompletion keeps the messages the state builder read
    fn messages(self, request: &RequestMap) -> Option<Messages> {
        let field = |name: &str| match request.get(name) {
            Some(Json::Text(text)) => Some(Messages::Text(text.clone())),
            Some(Json::List(items)) => Some(Messages::Values(items.clone())),
            Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Object(_)) | None => None,
        };
        let text = |fallback: &str| Messages::Text(fallback.to_owned());
        match self {
            Self::ImageGeneration => field("prompt"),
            Self::Moderation => field("input"),
            Self::Rerank => field("query"),
            Self::Speech => Some(field("input").unwrap_or_else(|| text("speech"))),
            Self::Responses => Some(
                field("input")
                    .or_else(|| field("messages"))
                    .unwrap_or_else(|| text("default-message-value")),
            ),
            // the caller wrote the upload's content hash into metadata, as function_setup does
            Self::Transcription => {
                if let Some(Json::Object(metadata)) = request.get("metadata")
                    && let Some(Json::Text(checksum)) = metadata.get("file_checksum")
                {
                    return Some(Messages::Text(checksum.clone()));
                }
                None
            }
            Self::Completion => None,
        }
    }

    // the request's turn_off_message_logging and callback keys, the wrapper's start and the logged input, before the stamp copies them into the details
    pub(crate) fn prepare(
        self,
        state: &mut LoggingState,
        request: &RequestMap,
        started: DateTime<FixedOffset>,
    ) -> Result<(), OwnCallError> {
        let mut privacy: PrivacyRequest = serde_json::to_value(request)
            .and_then(serde_json::from_value)
            .map_err(OwnCallError::Request)?;
        // the classifier forwards its parent's trusted metadata, which initialize_standard_callback_dynamic_params reads past
        if matches!(self, Self::Completion | Self::Responses) {
            for slot in [privacy.litellm_metadata.as_mut(), privacy.metadata.as_mut()]
                .into_iter()
                .flatten()
            {
                slot.callback_params
                    .retain(|name, _| !TRUSTED_FIELDS.contains(&name.as_str()));
            }
        }
        state.start_time = started;
        let start = Json::Text(started.to_rfc3339());
        state
            .model_call_details
            .insert("start_time".to_owned(), start);
        state.callback_dynamic_params = privacy
            .dynamic_params(PrivacyContext::default())
            .map_err(OwnCallError::Privacy)?;
        if let Some(messages) = self.messages(request) {
            let input = Json::from(&messages);
            state.model_call_details.insert("input".to_owned(), input);
            update_messages(state, messages.normalized());
        }
        Ok(())
    }
}

impl OwnCallLoggingSlot {
    // @client builds the object only for a router call whose caller handed it none
    pub(crate) async fn open_unhanded(
        &self,
        server: &Weak<ServerState>,
        request: &GenericRequest,
        route: OwnRoute,
        started: DateTime<FixedOffset>,
    ) -> Result<Option<(OwnCall, LoggingState)>, GenericError> {
        if request.logging.is_some() {
            return Ok(None);
        }
        let opened = OwnCall::open(self, server, &request.args, route, started).await;
        opened
            .map(Some)
            .map_err(|error| GenericError::from(CallError::from(error).class))
    }
}

impl OwnCall {
    // function_setup raises when it cannot build the object, so the call fails before the provider sees it; the request map keeps its litellm_call_id, so every attempt of one request logs under the request's id
    pub(crate) async fn open(
        slot: &OwnCallLoggingSlot,
        server: &Weak<ServerState>,
        request: &RequestMap,
        route: OwnRoute,
        started: DateTime<FixedOffset>,
    ) -> Result<(Self, LoggingState), OwnCallError> {
        let live = server.upgrade().ok_or(OwnCallError::ServerGone)?;
        let logging = slot
            .0
            .get_or_try_init(|| async { OwnCallLogging::for_server(&live).map(Arc::new) })
            .await?;
        let route_type = route.route_type();
        let mut state = logging.state(request, route_type)?;
        route.prepare(&mut state, request, started)?;
        stamp_state(&mut state, request, Some(<&str>::from(route_type)))
            .map_err(OwnCallError::Stamp)?;
        let call = Self {
            logging: Arc::clone(logging),
            started,
        };
        Ok((call, state))
    }

    // failure_handler and async_failure_handler on the call's own object, which the router's failure callback cools from
    pub(crate) async fn failed(
        self,
        handle: LoggingHandle,
        class: &ErrorClass,
        headers: Option<&ResponseHeaders>,
        end: DateTime<FixedOffset>,
    ) {
        let mut raised = CallError::from(class.clone());
        raised.response_headers = headers.cloned().map(Box::new);
        self.logging
            .failed(&handle, &raised, self.started, end)
            .await;
    }

    // a router call's failure, with the headers of the provider that answered it
    pub(crate) async fn failed_call(
        self,
        state: LoggingState,
        error: &GenericError,
        end: DateTime<FixedOffset>,
    ) {
        let headers = match error {
            GenericError::Failed(failure) => failure.response_headers.as_deref(),
            GenericError::UnknownCallType(_) => None,
        };
        let handle = OwnCallLogging::handle(state);
        self.failed(handle, &error.class(), headers, end).await;
    }
}
