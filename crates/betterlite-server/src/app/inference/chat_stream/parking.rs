use std::sync::{Arc, Mutex};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::model_registration::JsonObject;
use betterlite_tokenizer::count::Counter;

use super::{ChatStreamError, StreamCaller};
use crate::app::inference::success_logging::SuccessExit;
use crate::app::inference::success_logging::deferred::StreamSuccess;
use crate::passthrough_runtime::cost::slot_costs::SlotCosts;
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::proxy_logging::deferred_stream::arming::{RequestArm, StreamProducer, arm_request};
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;

// What one streamed request arms over: its state and data, the route's counter and caller, its success exit and who produces the stream
pub(crate) struct StreamParking<'arm> {
    pub(crate) server: &'arm Arc<ServerState>,
    pub(crate) state: &'arm Arc<Mutex<LoggingState>>,
    pub(crate) data: &'arm JsonObject,
    pub(crate) counter: &'arm Arc<Counter>,
    pub(crate) key: &'arm UserAPIKeyAuth,
    pub(crate) exit: SuccessExit,
    pub(crate) producer: StreamProducer,
    pub(crate) route_type: RouteType,
}

// _arm_deferred_stream_dispatch for the chat route: CustomStreamWrapper parks its success log while post-call guardrails are active
pub(super) async fn chat_parking(
    caller: &StreamCaller,
    counter: &Arc<Counter>,
    key: &UserAPIKeyAuth,
) -> Result<Option<Arc<RequestParking>>, ChatStreamError> {
    let Some(state) = caller.logging.as_ref() else {
        return Ok(None);
    };
    let server = &caller.server;
    let exit = SuccessExit::for_server(server).map_err(|source| ChatStreamError::Wiring {
        source: Box::new(source),
    })?;
    stream_parking(StreamParking {
        server,
        state,
        data: &caller.data,
        counter,
        key,
        exit,
        producer: StreamProducer::ChatWrapper,
        route_type: RouteType::Completion,
    })
    .await
}

// _arm_deferred_stream_dispatch over one request's state; the value round trip keeps arbitrary_precision numbers as numbers
pub(crate) async fn stream_parking(
    arm: StreamParking<'_>,
) -> Result<Option<Arc<RequestParking>>, ChatStreamError> {
    let request_data: RequestData = serde_json::to_value(arm.data)
        .and_then(serde_json::from_value)
        .map_err(|source| ChatStreamError::RequestData { source })?;
    let server = arm.server;
    let request = RequestArm {
        producer: arm.producer,
        route_type: arm.route_type,
        key: Arc::new(arm.key.clone()),
        request_data,
        state: Arc::clone(arm.state),
        success: Arc::new(StreamSuccess {
            state: Arc::clone(arm.state),
            exit: arm.exit,
        }),
        costs: Arc::new(SlotCosts {
            server: Arc::clone(server),
            counter: Arc::new(TokenizerCounter {
                counter: Arc::clone(arm.counter),
            }),
        }),
        logging: Arc::clone(&server.shared.proxy_logging),
        tasks: server.shared.http.tracker.clone(),
    };
    Ok(arm_request(request).await)
}

mod tests;
