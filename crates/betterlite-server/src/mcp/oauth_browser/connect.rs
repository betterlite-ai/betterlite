use std::sync::Arc;

use axum::extract::{Request, State};
use axum::response::Response;
use betterlite_core::api::request_form::values::FormParts;
use betterlite_mcp::gateway_authorize::connect::{
    CompleteFlowRequest, ConnectFlowCall, ConnectPorts, FlowForm, complete_connect_flow,
    describe_connect_flow,
};
use betterlite_mcp::gateway_authorize::reply::{FlowTokenSource, RequestView};
use betterlite_mcp::gateway_dcr::ports::{LookupConsentTeams, LookupServerReachability};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend;
use chrono::Utc;

use super::ports::{CredentialRead, RedirectTrust, SessionReader};
use super::reply::{self, QueryValues};
use super::vendor_state::VendorState;
use super::{OauthBrowser, OauthBrowserError};
use crate::api::request_form::{FORM_CONTENT_TYPES, last_value, read_form, validation_body};
use crate::mcp::oauth_routes::ports::{OauthFlows, RequestParts};

pub(crate) async fn describe_endpoint<
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
>(
    State(browser): State<
        Arc<OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>>,
    >,
    request: Request,
) -> Result<Response, OauthBrowserError> {
    let (parts, _body) = request.into_parts();
    let snapshot = reply::request_parts(&parts, &browser.trusted_network);
    let base_url = reply::request_base_url(&parts, &browser.trusted_network);
    let view = reply::request_view(&snapshot, &base_url);
    let values = QueryValues::read(&snapshot);
    values.require(&["flow"])?;
    let handle = values.text("flow").unwrap_or_default();
    let session_user_id = browser.sessions.session_user_id(&snapshot).await;
    let vendor = VendorState {
        read: &browser.credentials,
        now: browser.clock.now().with_timezone(&Utc),
        buffer_seconds: browser.token_expiry_buffer_seconds,
    };
    let call = ConnectFlowCall {
        view: &view,
        handle,
        session_user_id: session_user_id.as_deref(),
        now: browser.clock.now().timestamp(),
    };
    let answer = {
        let servers = browser.registry.read().await;
        let ports = ConnectPorts {
            registry: &servers,
            vendor: &vendor,
            reachability: &browser.reachability,
        };
        describe_connect_flow(&call, &ports, &browser.cipher).await
    };
    Ok(reply::gateway_response(answer))
}

pub(crate) async fn complete_endpoint<
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
>(
    State(browser): State<
        Arc<OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>>,
    >,
    request: Request,
) -> Result<Response, OauthBrowserError> {
    let (parts, body) = request.into_parts();
    let snapshot = reply::request_parts(&parts, &browser.trusted_network);
    let base_url = reply::request_base_url(&parts, &browser.trusted_network);
    let view = reply::request_view(&snapshot, &base_url);
    let form = read_form(Request::from_parts(parts, body), FORM_CONTENT_TYPES)
        .await
        .map_err(OauthBrowserError::FormRejected)?;
    let Some(handle) = last_value(&form, "flow") else {
        return Err(OauthBrowserError::Form(validation_body(&["flow"])));
    };
    Ok(complete_flow(&browser, &snapshot, &view, handle, &form).await)
}

async fn complete_flow<
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
>(
    browser: &OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    snapshot: &RequestParts,
    view: &RequestView,
    handle: &str,
    form: &FormParts,
) -> Response {
    let session_user_id = browser.sessions.session_user_id(snapshot).await;
    let vendor = VendorState {
        read: &browser.credentials,
        now: browser.clock.now().with_timezone(&Utc),
        buffer_seconds: browser.token_expiry_buffer_seconds,
    };
    let complete = CompleteFlowRequest {
        call: ConnectFlowCall {
            view,
            handle,
            session_user_id: session_user_id.as_deref(),
            now: browser.clock.now().timestamp(),
        },
        form: FlowForm {
            delivery: last_value(form, "delivery"),
            team_id: last_value(form, "team_id"),
            decision: last_value(form, "decision"),
        },
    };
    let answer = {
        let servers = browser.registry.read().await;
        let ports = ConnectPorts {
            registry: &servers,
            vendor: &vendor,
            reachability: &browser.reachability,
        };
        complete_connect_flow(
            &complete,
            &ports,
            &browser.cipher,
            &browser.guard,
            browser.tokens.as_ref(),
        )
        .await
    };
    reply::gateway_response(answer)
}

mod tests;
