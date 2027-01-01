pub(crate) mod tests;

use std::sync::{Arc, Weak};

use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::GenericError;
use chrono::{DateTime, FixedOffset, Utc};
use tokio::sync::{Mutex, OnceCell};

use super::stamp_state;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;

// the exits compile their redaction patterns, so an owner builds them on its first call, once the logging wiring is installed
#[derive(Default)]
pub(crate) struct OwnCallLoggingSlot(OnceCell<Arc<OwnCallLogging>>);

// the logging object the @client wrapper builds for one call no caller handed one, with the attempt's litellm_params on it
pub(crate) struct OwnCall {
    logging: Arc<OwnCallLogging>,
    // a provider handler writes its request and response onto it across its awaits
    pub(crate) state: Mutex<LoggingState>,
    started: DateTime<FixedOffset>,
}

impl OwnCallLoggingSlot {
    // function_setup raises when it cannot build the object, so the call fails before the provider sees it
    pub(crate) async fn open(
        &self,
        server: &Weak<ServerState>,
        request: &RequestMap,
        route_type: RouteType,
    ) -> Result<OwnCall, CallError> {
        let live = server
            .upgrade()
            .ok_or_else(|| CallError::from(plain_error("the server this call logs on stopped")))?;
        let logging = self
            .0
            .get_or_try_init(|| async { OwnCallLogging::for_server(&live).map(Arc::new) })
            .await
            .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
        OwnCall::open(logging, request, route_type)
    }

    // @client builds the object only for a router call whose caller handed it none
    pub(crate) async fn open_unhanded(
        &self,
        server: &Weak<ServerState>,
        request: &GenericRequest,
        route_type: RouteType,
    ) -> Result<Option<OwnCall>, GenericError> {
        if request.logging.is_some() {
            return Ok(None);
        }
        let opened = self.open(server, &request.args, route_type).await;
        opened
            .map(Some)
            .map_err(|error| GenericError::from(error.class))
    }
}

impl OwnCall {
    // the request map keeps its litellm_call_id, so every attempt of one request logs under the request's id
    fn open(
        logging: &Arc<OwnCallLogging>,
        request: &RequestMap,
        route_type: RouteType,
    ) -> Result<Self, CallError> {
        let started = Utc::now().fixed_offset();
        let mut state = logging
            .state(request, route_type)
            .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
        stamp_state(&mut state, request, Some(<&str>::from(route_type)))?;
        Ok(Self {
            logging: Arc::clone(logging),
            state: Mutex::new(state),
            started,
        })
    }

    pub(crate) fn served(self, result: SuccessResult) {
        let handle = OwnCallLogging::handle(self.state.into_inner());
        self.logging
            .served(&handle, result, Utc::now().fixed_offset());
    }

    // failure_handler and async_failure_handler on the call's own object, which the router's failure callback cools from
    pub(crate) async fn failed(self, class: &ErrorClass, headers: Option<&ResponseHeaders>) {
        let handle = OwnCallLogging::handle(self.state.into_inner());
        let ended = Utc::now().fixed_offset();
        let mut raised = CallError::from(class.clone());
        raised.response_headers = headers.cloned().map(Box::new);
        self.logging
            .failed(&handle, &raised, self.started, ended)
            .await;
    }

    // a router call's failure, with the headers of the provider that answered it
    pub(crate) async fn failed_call(self, error: &GenericError) {
        let headers = match error {
            GenericError::Failed(failure) => failure.response_headers.as_deref(),
            GenericError::UnknownCallType(_) => None,
        };
        self.failed(&error.class(), headers).await;
    }
}
