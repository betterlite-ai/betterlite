use axum::extract::Request;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_body::JsonObject;
use bytes::Bytes;

use crate::passthrough_route_factory::{
    EndpointCall, PassThroughRouteParams, PassThroughState, set_passthrough_state,
};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::sso_login_entry::response::proxy_exception;

// B3600's two state keys: the parsed object for the relay's hooks, and the exact bytes that were signed
pub(super) fn set_state(request: &mut Request, body: JsonObject, raw: Vec<u8>) {
    set_passthrough_state(
        request.extensions_mut(),
        PassThroughState {
            custom_body: Some(body.into_iter().collect()),
            raw_body: Some(Bytes::from(raw)),
            deployment_model_info: None,
        },
    );
}

// B3615's handler call, with the pass-through exception answered the way every pass-through route answers it
pub(super) async fn relay_to_routes(
    routes: &dyn PassThroughRoutes,
    params: PassThroughRouteParams,
    request: &mut Request,
    response: Response,
    auth: &UserAPIKeyAuth,
) -> Response {
    let call = EndpointCall {
        request,
        response,
        auth,
        subpath: None,
    };
    match routes.call_route(params, call).await {
        Ok(response) => response,
        Err(exception) => proxy_exception(&exception),
    }
}
