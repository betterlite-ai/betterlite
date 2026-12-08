use axum::http::StatusCode;
use betterlite_mcp::gateway_authorize::url_parts::relative_request_url;
use betterlite_mcp::oauth_state::query::append_query_params;
use betterlite_mcp::server_record::MCPServer;

use super::authorize::{bridge_access_denied_redirect, redirect_reply};
use super::{RequestBase, UserAccess};
use crate::mcp::oauth_routes::ports::{FlowError, FlowReply, RequestParts};

// _resolve_oauth_authorization_user's outcome: the subject, or the redirect the browser follows instead.
pub(crate) enum Subject {
    User(String),
    Redirect(FlowReply),
}

// The request, the server and the resolved ports one authorization-subject decision reads.
pub(crate) struct SubjectCall<'flow, Users> {
    pub(crate) users: &'flow Users,
    pub(crate) base_url: &'flow dyn RequestBase,
    pub(crate) request: &'flow RequestParts,
    pub(crate) server: &'flow MCPServer,
    pub(crate) redirect_uri: &'flow str,
    pub(crate) state: &'flow str,
    pub(crate) enforce_binding: bool,
}

// _resolve_oauth_authorization_user (L895-L918): no cookie grant replaces a denied credential.
pub(crate) async fn resolve_authorization_user<Users>(
    call: &SubjectCall<'_, Users>,
) -> Result<Subject, FlowError>
where
    Users: UserAccess,
{
    let use_gateway =
        call.enforce_binding && call.users.uses_gateway_credential(call.request).await;
    let request_user_id = if use_gateway {
        call.users
            .authorize_credential_user(call.request, &call.server.fields.server_id)
            .await
    } else {
        None
    };
    if use_gateway && request_user_id.is_none() {
        let denied = bridge_access_denied_redirect(call.server, call.redirect_uri, call.state)?;
        return Ok(Subject::Redirect(denied));
    }
    let resolved_user = match request_user_id.filter(|candidate_id| !candidate_id.is_empty()) {
        Some(user_id) => Some(user_id),
        None => call.users.session_user_id(call.request).await,
    };
    let Some(user_id) = resolved_user else {
        return Ok(Subject::Redirect(redirect_to_login(
            call.base_url,
            call.request,
        )?));
    };
    let reachable = call
        .users
        .user_can_reach(&user_id, &call.server.fields.server_id)
        .await?;
    if !reachable {
        let denied = bridge_access_denied_redirect(call.server, call.redirect_uri, call.state)?;
        return Ok(Subject::Redirect(denied));
    }
    Ok(Subject::User(user_id))
}

// _redirect_to_litellm_login (L431-L450): the SSO callback brings the browser back to this request.
pub(crate) fn redirect_to_login(
    base_url: &dyn RequestBase,
    request: &RequestParts,
) -> Result<FlowReply, FlowError> {
    let target = format!("{}/sso/key/generate", base_url.request_base_url(request));
    let relative = relative_request_url(request.uri.path(), request.uri.query());
    let params = [("return_to".to_owned(), relative)];
    let location = append_query_params(&target, &params);
    redirect_reply(&location, StatusCode::TEMPORARY_REDIRECT, None)
}

mod tests;
