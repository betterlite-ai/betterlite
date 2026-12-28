use std::sync::Arc;

use axum::extract::{Extension, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use super::body::json_body;
use super::ports::{Authentication, CompactCall, ResponsesInputTokensState};
use crate::api::anthropic_messages_routes::errors::answer::missing_key_response;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::passthrough_route_helpers::body::read_failure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};

// compact_response: the pre-call step first, then B014's processor with route_type acompact_responses and no model
pub(super) async fn responses_compact(
    State(state): State<Arc<ResponsesInputTokensState>>,
    caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Response {
    let (auth, key) = match verified_caller(&state, caller) {
        Ok(pair) => pair,
        Err(response) => return *response,
    };
    process_compact(&state, &auth, &key, request).await
}

// the route dependency's two answers: the shared 401 envelope, or a key built from the caller's key record
fn verified_caller(
    state: &ResponsesInputTokensState,
    caller: Option<Extension<AuthContext>>,
) -> Result<(UserAPIKeyAuth, MessagesKey), Box<Response>> {
    let identity = caller.map(|Extension(context)| context);
    if state.authentication == Authentication::Required && identity.is_none() {
        return Err(Box::new(missing_key_response()));
    }
    let source_key = identity
        .as_ref()
        .and_then(|context| context.principal.source_key.0.as_ref());
    let Ok(auth) = default_management_auth(source_key) else {
        return Err(Box::new(
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
        ));
    };
    let Ok(key) = MessagesKey::new(&auth) else {
        return Err(Box::new(
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
        ));
    };
    Ok((auth, key))
}

async fn process_compact(
    state: &Arc<ResponsesInputTokensState>,
    auth: &UserAPIKeyAuth,
    key: &MessagesKey,
    mut request: Request,
) -> Response {
    let body = match json_body(state, &mut request).await {
        Ok(body) => body,
        Err(error) => return read_failure(&error),
    };
    let (parts, _body) = request.into_parts();
    let input = PreCallInput {
        data: body.into_iter().collect(),
        request: &parts,
        key,
        route_type: RouteType::CompactResponses,
        version: Some(state.version.as_str()),
        model: None,
        skip_guardrails: false,
    };
    let output = match state.pre_call.pre_call(input).await {
        Ok(output) => output,
        Err(error) => {
            return state
                .compact
                .handle_exception(error.failure, &error.data, auth)
                .await;
        }
    };
    let PreCallOutput { data, logging } = output;
    let call = CompactCall {
        data: &data,
        logging,
        request: &parts,
        key: auth,
        route_type: RouteType::CompactResponses,
        version: state.version.as_str(),
        model: None,
    };
    match state.compact.process(call).await {
        Ok(response) => response,
        Err(failure) => state.compact.handle_exception(failure, &data, auth).await,
    }
}
