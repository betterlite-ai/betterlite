use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::IntoResponse as _;
use betterlite_mcp::gateway_authorize::reply::FlowCookie;
use betterlite_mcp::oauth_resource::base_url::RequestOrigin;
use betterlite_mcp::oauth_state::query::append_query_params;
use betterlite_mcp::oauth_state::state::encode_state;
use betterlite_mcp::oauth_state::state_cookie::{StateCookie, set_state_cookie};
use betterlite_mcp::redirect_trust::RedirectAllowlists;
use betterlite_mcp::redirect_trust::trusted::validate_trusted_redirect_uri;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_record::binding::BindingMode;
use betterlite_models::decisions::Json;

use self::params::{
    authorize_params, base_url_without_query, merged_url, relay_redirect, sealed_state,
};
use super::subject::{Subject, SubjectCall};
use super::{AuthFlows, Random};
use crate::mcp::dcr_flows::DiscoveryJoin;
use crate::mcp::dcr_flows::shared::{
    bridge_relays_registration, endpoint_not_configured_detail, redirect_rejection,
    register_needed_endpoint, require_s256, server_not_oauth2, server_with_endpoints,
};
use crate::mcp::oauth_browser::reply::cookies::append_cookies;
use crate::mcp::oauth_routes::oauth2_gate::ensure_oauth2;
use crate::mcp::oauth_routes::ports::{AuthorizeArgs, FlowBody, FlowError, FlowReply};
use betterlite_server_base::docs_routes::redirect_location;

mod params;

impl<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
    AuthFlows<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
where
    Join: DiscoveryJoin + Sync,
    Users: super::UserAccess,
    Bridge: Sync,
    Binding: Sync,
    Form: Sync,
    Faults: Sync,
    Tokens: Sync,
    Entropy: Random,
{
    // authorize_with_server (L921-L1040): the relay arm first, then the callback redirect with sealed state.
    pub async fn authorize_with_server(
        &self,
        args: AuthorizeArgs<'_>,
    ) -> Result<FlowReply, FlowError> {
        ensure_oauth2(args.server).map_err(|rejection| server_not_oauth2(rejection.message))?;
        let server =
            server_with_endpoints(&self.join, args.server.clone(), register_needed_endpoint)
                .await?;
        authorization_url(&server)?;
        let enforce_binding = enforce_mode(&server);
        if enforce_binding {
            require_s256(args.code_challenge, args.code_challenge_method)?;
        }
        if let Some(reply) = bridge_relay_reply(&server, &args)? {
            return Ok(reply);
        }
        let request_base_url = self.base_url.request_base_url(args.request);
        validate_redirect(
            self.redirect_allowlists.as_ref(),
            &request_base_url,
            args.redirect_uri,
        )?;
        let subject_checked =
            enforce_binding || (server.is_dcr_bridge() && server.is_oauth_delegate());
        let litellm_user_id = if subject_checked {
            match self
                .authorize_subject(&server, &args, enforce_binding)
                .await?
            {
                Subject::User(user_id) => Some(user_id),
                Subject::Redirect(reply) => return Ok(reply),
            }
        } else {
            None
        };
        self.callback_reply(
            &server,
            &args,
            litellm_user_id.as_deref(),
            &request_base_url,
        )
    }

    async fn authorize_subject(
        &self,
        server: &MCPServer,
        args: &AuthorizeArgs<'_>,
        enforce_binding: bool,
    ) -> Result<Subject, FlowError> {
        let call = SubjectCall {
            users: &self.users,
            base_url: self.base_url.as_ref(),
            request: args.request,
            server,
            redirect_uri: args.redirect_uri,
            state: args.state,
            enforce_binding,
        };
        super::subject::resolve_authorization_user(&call).await
    }

    // The upstream url, the sealed state cookie and the relay state are the callback arm's reply.
    fn callback_reply(
        &self,
        server: &MCPServer,
        args: &AuthorizeArgs<'_>,
        litellm_user_id: Option<&str>,
        request_base_url: &str,
    ) -> Result<FlowReply, FlowError> {
        let nonce = enforce_mode(server).then(|| self.entropy.url_safe_token(32));
        let base_url = base_url_without_query(args.redirect_uri);
        let sealed = sealed_state(server, args, &base_url, litellm_user_id, nonce.as_deref());
        let encoded_state = encode_state(self.cipher.as_ref(), &sealed);
        let relay_state = self.entropy.url_safe_token(32);
        let params = authorize_params(
            server,
            args,
            nonce.as_deref(),
            &relay_state,
            request_base_url,
        );
        let upstream_url = authorization_url(server)?;
        let location = merged_url(upstream_url, &params)?;
        let state_cookie = set_state_cookie(request_base_url, &relay_state, &encoded_state);
        redirect_reply(
            &location,
            StatusCode::TEMPORARY_REDIRECT,
            Some(&state_cookie),
        )
    }
}

#[must_use]
pub(crate) fn enforce_mode(server: &MCPServer) -> bool {
    server
        .fields
        .oauth_identity_binding
        .as_ref()
        .is_some_and(|binding| binding.mode == BindingMode::Enforce)
}

fn authorization_url(server: &MCPServer) -> Result<&str, FlowError> {
    let Some(url) = server.effective_authorization_url() else {
        return Err(FlowError {
            status: StatusCode::BAD_REQUEST,
            detail: Json::Text(endpoint_not_configured_detail(
                server,
                "authorization url",
                "set Authorization URL and Token URL manually",
                "set Issuer to discover them from the identity provider (RFC 8414)",
            )),
        });
    };
    Ok(url)
}

// The relay arm runs only for a DCR bridge whose upstream holds the client registration.
fn bridge_relay_reply(
    server: &MCPServer,
    args: &AuthorizeArgs<'_>,
) -> Result<Option<FlowReply>, FlowError> {
    if !server.is_dcr_bridge() {
        return Ok(None);
    }
    let (challenge, method) = require_s256(args.code_challenge, args.code_challenge_method)?;
    if !(bridge_relays_registration(server) && args.ephemeral_dcr_client.is_none()) {
        return Ok(None);
    }
    Ok(Some(relay_redirect(server, args, &challenge, &method)?))
}

fn validate_redirect(
    allowlists: &RedirectAllowlists,
    request_base_url: &str,
    redirect_uri: &str,
) -> Result<(), FlowError> {
    let origin = RequestOrigin {
        base_url: request_base_url,
        x_forwarded_proto: None,
        x_forwarded_host: None,
        x_forwarded_port: None,
        from_trusted_proxy: false,
    };
    validate_trusted_redirect_uri(&origin, "", redirect_uri, allowlists)
        .map_err(|rejection| redirect_rejection(&rejection))
}

pub(super) fn redirect_reply(
    location: &str,
    status: StatusCode,
    cookie: Option<&StateCookie>,
) -> Result<FlowReply, FlowError> {
    let mut headers = HeaderMap::new();
    let quoted = redirect_location(None, location);
    let value = HeaderValue::from_str(&quoted).map_err(|_error| FlowError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        detail: Json::Text("the gateway could not read the OAuth redirect URL".to_owned()),
    })?;
    headers.insert(header::LOCATION, value);
    if let Some(state_cookie) = cookie {
        headers.insert(header::SET_COOKIE, state_cookie_header(state_cookie)?);
    }
    Ok(FlowReply {
        status,
        headers,
        body: FlowBody::Redirect,
    })
}

// Starlette renders Set-Cookie through SimpleCookie; B7321's renderer matches its quoting and order.
fn state_cookie_header(cookie: &StateCookie) -> Result<HeaderValue, FlowError> {
    let max_age = i64::try_from(cookie.max_age).map_err(|_error| FlowError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        detail: Json::Text("the gateway could not read the OAuth redirect URL".to_owned()),
    })?;
    let flow = FlowCookie {
        name: cookie.name.clone(),
        value: cookie.value.clone(),
        max_age_seconds: max_age,
        path: cookie.path.clone(),
        secure: cookie.secure,
    };
    let mut response = StatusCode::OK.into_response();
    append_cookies(&mut response, Some(&flow), None);
    response
        .headers()
        .get(header::SET_COOKIE)
        .cloned()
        .ok_or_else(|| FlowError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            detail: Json::Text("the gateway could not read the OAuth redirect URL".to_owned()),
        })
}

// _bridge_access_denied_redirect (L863-L875): the denial reaches the already-validated client redirect_uri.
pub(super) fn bridge_access_denied_redirect(
    server: &MCPServer,
    redirect_uri: &str,
    state: &str,
) -> Result<FlowReply, FlowError> {
    let label = server
        .fields
        .alias
        .as_deref()
        .filter(|alias| !alias.is_empty())
        .or_else(|| {
            server
                .fields
                .server_name
                .as_deref()
                .filter(|name| !name.is_empty())
        })
        .unwrap_or(&server.fields.server_id);
    let description = format!(
        "the signed-in user has no access to MCP server '{label}' on this gateway; \
         grant it through a team or user object permission, or mark the server allow_all_keys"
    );
    let mut params = vec![
        ("error".to_owned(), "access_denied".to_owned()),
        ("error_description".to_owned(), description),
    ];
    if !state.is_empty() {
        params.push(("state".to_owned(), state.to_owned()));
    }
    let location = append_query_params(redirect_uri, &params);
    redirect_reply(&location, StatusCode::FOUND, None)
}

mod tests;
