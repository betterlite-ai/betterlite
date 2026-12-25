use axum::extract::{Request, State};
use axum::response::Response;
use betterlite_core::api::request_form::values::FormParts;
use betterlite_mcp::gateway_authorize::connect::{
    CompleteFlowRequest, ConnectFlowCall, ConnectPorts, FlowForm, complete_connect_flow,
    describe_connect_flow,
};
use betterlite_mcp::gateway_authorize::reply::GatewayReply;
use betterlite_mcp::gateway_dcr::ports::{LookupConsentTeams, LookupServerReachability};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend;
use chrono::Utc;

use super::ports::{CredentialRead, RedirectTrust, SessionReader};
use super::reply::{self, QueryValues, RequestContext};
use super::vendor_state::VendorState;
use super::{AUTHORIZE_FLOW_PATH, BrowserState, OauthBrowser, OauthBrowserError};
use crate::mcp::oauth_routes::ports::OauthFlows;
use crate::mcp::oauth_routes::wire::query_parameters;
use betterlite_server_base::request_form::{
    FORM_CONTENT_TYPES, last_value, read_form, validation_body,
};

// GET /authorize/flow describes a flow, POST /authorize/complete finishes it
pub(crate) async fn connect_endpoint<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>(
    State(browser): BrowserState<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    request: Request,
) -> Result<Response, OauthBrowserError>
where
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
{
    let (parts, body) = request.into_parts();
    let describe = parts.uri.path().ends_with(AUTHORIZE_FLOW_PATH);
    let context = reply::request_context(&parts, &browser.trusted_network);
    if describe {
        let values = QueryValues::from(query_parameters(context.snapshot.uri.query()));
        values.require(&["flow"])?;
        let handle = values.text("flow").unwrap_or_default();
        return Ok(connect_answer(&browser, &context, handle, None).await);
    }
    let form = read_form(Request::from_parts(parts, body), FORM_CONTENT_TYPES)
        .await
        .map_err(OauthBrowserError::FormRejected)?;
    let Some(handle) = last_value(&form, "flow") else {
        return Err(OauthBrowserError::Form(validation_body(&["flow"])));
    };
    Ok(connect_answer(&browser, &context, handle, Some(&form)).await)
}

async fn connect_answer<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>(
    browser: &OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    context: &RequestContext,
    handle: &str,
    form: Option<&FormParts>,
) -> Response
where
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
{
    let session_user_id = browser.sessions.session_user_id(&context.snapshot).await;
    let call = ConnectFlowCall {
        view: &context.view,
        handle,
        session_user_id: session_user_id.as_deref(),
        now: browser.clock.now().timestamp(),
    };
    let vendor = VendorState {
        read: &browser.credentials,
        now: browser.clock.now().with_timezone(&Utc),
        buffer_seconds: browser.token_expiry_buffer_seconds,
    };
    let answer = {
        let servers = browser.registry.read().await;
        let ports = ConnectPorts {
            registry: &servers,
            vendor: &vendor,
            reachability: &browser.reachability,
        };
        let flow_reply = answer_for(browser, &call, &ports, form).await;
        // significant_drop_tightening cannot see that the ports borrow the guard through the await
        drop(servers);
        flow_reply
    };
    reply::gateway_response(answer)
}

async fn answer_for<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>(
    browser: &OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    call: &ConnectFlowCall<'_>,
    ports: &ConnectPorts<'_, VendorState<'_, Credentials>, Reach>,
    form: Option<&FormParts>,
) -> GatewayReply
where
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
{
    match form {
        Some(form_parts) => {
            complete_connect_flow(
                &CompleteFlowRequest {
                    call: ConnectFlowCall {
                        view: call.view,
                        handle: call.handle,
                        session_user_id: call.session_user_id,
                        now: call.now,
                    },
                    form: FlowForm {
                        delivery: last_value(form_parts, "delivery"),
                        team_id: last_value(form_parts, "team_id"),
                        decision: last_value(form_parts, "decision"),
                    },
                },
                ports,
                &browser.cipher,
                &browser.guard,
                browser.tokens.as_ref(),
            )
            .await
        }
        None => describe_connect_flow(call, ports, &browser.cipher).await,
    }
}

mod tests;
