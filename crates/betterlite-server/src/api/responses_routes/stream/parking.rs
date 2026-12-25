use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};

use super::super::answer::{AnswerRequest, CalledRequest};
use super::StreamCall;
use crate::api::anthropic_messages_routes::errors::blocked::decision_object;
use crate::app::inference::chat_stream::parking::{StreamParking, native_parking};
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::state::ServerState;

// what the generator gets for one stream: the caller's key, the request's logging object and its parking, armed before the first chunk
pub(super) async fn stream_call(
    server: &Arc<ServerState>,
    request: &AnswerRequest<'_>,
    called: &CalledRequest,
) -> Result<StreamCall, AuthError> {
    let principal = request.context.map(|caller| &caller.principal);
    let source_key = principal.and_then(|caller| caller.source_key.0.as_ref());
    let key = default_management_auth(source_key)?;
    let parking = armed(server, request, called, &key).await;
    Ok(StreamCall {
        key,
        logging: Arc::clone(&called.log.state),
        parking,
    })
}

// _arm_deferred_stream_dispatch for an aresponses stream; without the route's counter it logs at its end
async fn armed(
    server: &Arc<ServerState>,
    request: &AnswerRequest<'_>,
    called: &CalledRequest,
    key: &UserAPIKeyAuth,
) -> Option<Arc<RequestParking>> {
    let counter = request.counter?;
    let data = decision_object(&called.hooked.data);
    native_parking(StreamParking {
        server,
        state: &called.log.state,
        data: &data,
        counter,
        key,
        exit: called.log.exit.clone(),
        route_type: RouteType::Responses,
    })
    .await
}
