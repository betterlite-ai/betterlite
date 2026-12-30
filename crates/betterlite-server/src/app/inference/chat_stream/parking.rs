use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_tokenizer::count::Counter;

use super::{ChatStreamError, StreamCaller};
use crate::app::inference::success_logging::SuccessExit;
use crate::app::inference::success_logging::deferred::StreamSuccess;
use crate::passthrough_runtime::cost::slot_costs::SlotCosts;
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::proxy_logging::deferred_stream::arming::{RequestArm, StreamProducer, arm_request};
use crate::spend::estimates::counter::TokenizerCounter;

// _arm_deferred_stream_dispatch for the chat route: CustomStreamWrapper parks its success log while post-call guardrails are active
pub(super) async fn chat_parking(
    caller: &StreamCaller,
    counter: &Arc<Counter>,
    key: &UserAPIKeyAuth,
) -> Result<Option<Arc<RequestParking>>, ChatStreamError> {
    let Some(state) = caller.logging.as_ref() else {
        return Ok(None);
    };
    let request_data: RequestData = serde_json::to_vec(&caller.data)
        .and_then(|encoded| serde_json::from_slice(&encoded))
        .map_err(|source| ChatStreamError::RequestData { source })?;
    let server = &caller.server;
    let exit = SuccessExit::for_server(server).map_err(|source| ChatStreamError::Wiring {
        source: Box::new(source),
    })?;
    let arm = RequestArm {
        producer: StreamProducer::ChatWrapper,
        route_type: RouteType::Completion,
        key: Arc::new(key.clone()),
        request_data,
        state: Arc::clone(state),
        success: Arc::new(StreamSuccess {
            state: Arc::clone(state),
            exit,
        }),
        costs: Arc::new(SlotCosts {
            server: Arc::clone(server),
            counter: Arc::new(TokenizerCounter {
                counter: Arc::clone(counter),
            }),
        }),
        logging: Arc::clone(&server.shared.proxy_logging),
        tasks: server.shared.http.tracker.clone(),
    };
    Ok(arm_request(arm).await)
}

mod tests;
