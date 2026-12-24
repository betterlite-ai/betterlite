mod forward;
mod page;
mod tests;

use axum::Json;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_error::envelope::DetailBody;
use betterlite_mcp::gateway_dcr::ports::{LookupConsentTeams, LookupServerReachability};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend;
use betterlite_mcp::oauth_state::SealCipher;
use betterlite_mcp::oauth_state::query::append_query_params;
use betterlite_mcp::oauth_state::state::{OauthState, decode_state};
use betterlite_mcp::oauth_state::state_cookie::{
    ClearCookie, clear_state_cookie, resolve_encoded_state, state_cookie_name,
};
use betterlite_models::decisions::Json as WireJson;
use tracing::info;

use self::forward::forwarded_code;
use self::page::{INCOMPLETE_BODY, error_page, missing_parameters_page};
use super::BrowserState;
use super::ports::{CredentialRead, RedirectTrust, SessionReader, TrustRejection};
use super::reply::{self, QueryValues, non_empty};
use crate::mcp::oauth_routes::ports::{OauthFlows, RequestParts};
use crate::mcp::oauth_routes::wire::query_parameters;

const INVALID_REDIRECT: &str = "Invalid redirect URI";

pub(crate) struct CallbackParams {
    pub(crate) code: Option<String>,
    pub(crate) state: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) error_description: Option<String>,
    pub(crate) error_uri: Option<String>,
}

pub(crate) struct CallbackPorts<'ports, R: ?Sized> {
    pub(crate) cipher: &'ports dyn SealCipher,
    pub(crate) redirects: &'ports R,
}

pub(crate) enum CallbackReply {
    Redirect {
        location: String,
        clear: Option<ClearCookie>,
    },
    Page {
        status: StatusCode,
        body: String,
        clear: Option<ClearCookie>,
    },
    Rejected(TrustRejection),
}

struct CallbackRequest<'call, R: ?Sized> {
    params: &'call CallbackParams,
    cookies: &'call [(String, String)],
    parts: &'call RequestParts,
    base_url: &'call str,
    ports: &'call CallbackPorts<'call, R>,
}

pub(crate) fn callback_reply<R>(
    params: &CallbackParams,
    cookies: &[(String, String)],
    parts: &RequestParts,
    base_url: &str,
    callback_ports: &CallbackPorts<'_, R>,
) -> CallbackReply
where
    R: RedirectTrust + ?Sized,
{
    let request = CallbackRequest {
        params,
        cookies,
        parts,
        base_url,
        ports: callback_ports,
    };
    non_empty(params.error.as_deref()).map_or_else(
        || success_reply(&request),
        |error| idp_error_reply(&request, error),
    )
}

fn idp_error_reply<R>(request: &CallbackRequest<'_, R>, error: &str) -> CallbackReply
where
    R: RedirectTrust + ?Sized,
{
    info!(
        error = %error,
        error_description = ?request.params.error_description,
        "MCP /callback received IdP error"
    );
    let description = request.params.error_description.as_deref();
    let Some(state) = non_empty(request.params.state.as_deref()) else {
        return error_page(error, description, None);
    };
    let cleared = clear_state_cookie(
        request.base_url,
        cookie_text(request.cookies, &state_cookie_name(state)).is_some(),
        state,
    );
    let encoded = resolve_encoded_state(&|name| cookie_text(request.cookies, name), state);
    let Ok(state_data) = decode_state(request.ports.cipher, &encoded) else {
        return error_page(error, description, cleared);
    };
    let Ok(redirect_uri) = validated_redirect(&state_data, request.parts, request.ports.redirects)
    else {
        return error_page(error, description, cleared);
    };
    let mut pairs = vec![("error".to_owned(), error.to_owned())];
    if let Some(text) = non_empty(description) {
        pairs.push(("error_description".to_owned(), text.to_owned()));
    }
    if let Some(error_uri) = non_empty(request.params.error_uri.as_deref()) {
        pairs.push(("error_uri".to_owned(), error_uri.to_owned()));
    }
    pairs.push(("state".to_owned(), state_data.original_state));
    CallbackReply::Redirect {
        location: append_query_params(&redirect_uri, &pairs),
        clear: cleared,
    }
}

fn success_reply<R>(request: &CallbackRequest<'_, R>) -> CallbackReply
where
    R: RedirectTrust + ?Sized,
{
    let (Some(code), Some(state)) = (
        non_empty(request.params.code.as_deref()),
        non_empty(request.params.state.as_deref()),
    ) else {
        return missing_parameters_page(request.params);
    };
    let cleared = clear_state_cookie(
        request.base_url,
        cookie_text(request.cookies, &state_cookie_name(state)).is_some(),
        state,
    );
    let encoded = resolve_encoded_state(&|name| cookie_text(request.cookies, name), state);
    let Ok(state_data) = decode_state(request.ports.cipher, &encoded) else {
        return CallbackReply::Page {
            status: StatusCode::OK,
            body: INCOMPLETE_BODY.to_owned(),
            clear: cleared,
        };
    };
    let redirect_uri = match validated_redirect(&state_data, request.parts, request.ports.redirects)
    {
        Ok(uri) => uri,
        Err(rejection) => return CallbackReply::Rejected(rejection),
    };
    let pairs = [
        (
            "code".to_owned(),
            forwarded_code(code, &state_data, request.ports.cipher),
        ),
        ("state".to_owned(), state_data.original_state),
    ];
    CallbackReply::Redirect {
        location: append_query_params(&redirect_uri, &pairs),
        clear: cleared,
    }
}

fn validated_redirect<R>(
    state: &OauthState,
    parts: &RequestParts,
    redirects: &R,
) -> Result<String, TrustRejection>
where
    R: RedirectTrust + ?Sized,
{
    let target = non_empty(state.client_redirect_uri.as_deref()).unwrap_or(state.base_url.as_str());
    if target.is_empty() {
        return Err(TrustRejection {
            status: StatusCode::BAD_REQUEST,
            detail: WireJson::Text(INVALID_REDIRECT.to_owned()),
        });
    }
    redirects.validate(parts, target)?;
    Ok(target.to_owned())
}

fn cookie_text(cookies: &[(String, String)], name: &str) -> Option<String> {
    cookies
        .iter()
        .rev()
        .find(|(cookie_name, _value)| cookie_name == name)
        .map(|(_cookie_name, value)| value.clone())
}

pub(crate) async fn callback_endpoint<
    Flows,
    Guard,
    Teams,
    Reach,
    Sessions,
    Redirects,
    Credentials,
>(
    State(browser): BrowserState<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    request: Request,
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
    let (parts, _body) = request.into_parts();
    let context = reply::request_context(&parts, &browser.trusted_network);
    let values = QueryValues::from(query_parameters(context.snapshot.uri.query()));
    let params = CallbackParams {
        code: values.text("code").map(str::to_owned),
        state: values.text("state").map(str::to_owned),
        error: values.text("error").map(str::to_owned),
        error_description: values.text("error_description").map(str::to_owned),
        error_uri: values.text("error_uri").map(str::to_owned),
    };
    let cookies = reply::cookies::cookie_pairs(&context.snapshot.headers);
    let callback_ports = CallbackPorts {
        cipher: browser.seal_cipher.as_ref(),
        redirects: &browser.redirects,
    };
    let answer = callback_reply(
        &params,
        &cookies,
        &context.snapshot,
        &context.base_url,
        &callback_ports,
    );
    callback_response(answer)
}

fn callback_response(answer: CallbackReply) -> Response {
    match answer {
        CallbackReply::Redirect { location, clear } => {
            let mut response = reply::redirect_response(StatusCode::FOUND, &location);
            if let Some(cookie) = &clear {
                reply::cookies::append_clear_cookie(&mut response, cookie);
            }
            response
        }
        CallbackReply::Page {
            status,
            body,
            clear,
        } => {
            let mut response = reply::html_response(status, body);
            if let Some(cookie) = &clear {
                reply::cookies::append_clear_cookie(&mut response, cookie);
            }
            response
        }
        CallbackReply::Rejected(rejection) => {
            let detail = DetailBody {
                detail: rejection.detail,
            };
            (rejection.status, Json(detail)).into_response()
        }
    }
}
