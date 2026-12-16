use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::ConnectInfo;
use axum::http::request::Parts;
use axum::http::{Extensions, HeaderMap, Request};
use betterlite_auth::auth_admission::destinations::safe_headers;
use betterlite_auth::auth_admission::principal::{PrincipalRequest, resolve_request_principal};
use betterlite_auth::auth_backend_dispatch::dispatch::{JwtDispatch, Outcome, dispatch_jwt};
use betterlite_auth::auth_backend_dispatch::ports::RequestContext;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_headers::mode::{SelectedValidator, select_mode};
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::oauth_tokens::check::check_oauth2_token;
use betterlite_auth::oauth_tokens::proxy_identity::handle_oauth2_proxy_request;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::credential::safe_hash_api_key;
use betterlite_auth::trusted_network::request::NetworkRequest;
use betterlite_models::model_registration::JsonObject;
use secrecy::{ExposeSecret as _, SecretString};

use crate::auth::auth_identity::credential_stages::{
    CredentialInput, CredentialStage, CredentialStep,
};
use crate::auth::auth_identity::{
    AuthContext, CarriedStageInput, StageFailure, StageInput, carried_stage_input,
};
use crate::auth::oauth_tokens::{context_for, value_error};
use crate::auth::query_json;
use crate::auth::route_match::decoded_route_path;
use crate::error_body::AuthenticationFailure;
use crate::state::ServerState;

pub mod rule;
mod tests;

// _user_api_key_auth_builder.backend_dispatch: OAuth2, then the proxy, then the JWT builder, then the key path.
pub(crate) async fn run(
    state: &Arc<ServerState>,
    parts: &Parts,
    body: &JsonObject,
    credential: Option<&SecretString>,
) -> Result<Option<AuthContext>, StageFailure> {
    let slot = &state.auth_backend_dispatch;
    let dispatch = slot.settings;
    let path = parts.uri.path();
    let route = decoded_route_path(path).unwrap_or_else(|| path.to_owned());
    let presented = credential.map_or("", |token| token.expose_secret());
    let selected = select_mode(
        presented,
        &route,
        dispatch.flags,
        slot.routing_overrides.as_deref(),
    );
    match selected {
        SelectedValidator::Key => Ok(None),
        SelectedValidator::Oauth2 => oauth2(state, credential.cloned()).await.map(Some),
        SelectedValidator::Oauth2Proxy => proxy(state, &parts.headers, &parts.extensions).map(Some),
        SelectedValidator::Jwt => jwt(state, parts, &route, body, credential.cloned())
            .await
            .map(Some),
    }
}

// Oauth2Handler.check_oauth2_token, also for a routing override that runs without the global OAuth2 switch.
async fn oauth2(
    state: &ServerState,
    token: Option<SecretString>,
) -> Result<AuthContext, StageFailure> {
    // LiteLLM hands the introspector the absent credential; betterlite refuses it at the gateway
    let Some(credential) = token else {
        return Err(StageFailure::from(AuthenticationFailure::Missing));
    };
    let settings = state.oauth_tokens.settings.as_ref();
    let transport = state.oauth_tokens.transport.as_ref();
    let checked = check_oauth2_token(settings, transport, &credential)
        .await
        .map_err(|error| {
            StageFailure::Credential(CredentialStage::BackendDispatch, value_error(&error))
        })?;
    let hashed = safe_hash_api_key(credential.expose_secret());
    Ok(context_for(
        checked,
        AuthMethod::Oauth2Introspection,
        Some(hashed),
    ))
}

// handle_oauth2_proxy_request reads the trusted proxy headers, never the bearer credential.
fn proxy(
    state: &ServerState,
    headers: &HeaderMap,
    extensions: &Extensions,
) -> Result<AuthContext, StageFailure> {
    let settings = state.oauth_tokens.settings.as_ref();
    let mappings = settings.config_mappings.as_ref();
    let peer_address = direct_peer(extensions);
    let network = NetworkRequest {
        peer: peer_address.as_deref(),
        x_forwarded_for: None,
        x_forwarded_proto: None,
        host: None,
        scheme: "",
    };
    let trusted = state.trusted_network.settings.as_ref();
    let mapped =
        handle_oauth2_proxy_request(headers, mappings, &network, trusted).map_err(|error| {
            StageFailure::Credential(CredentialStage::BackendDispatch, value_error(&error))
        })?;
    Ok(context_for(mapped, AuthMethod::Oidc, None))
}

// The JWT half of the builder: mapping first, then the standard builder with its budget sequence.
async fn jwt(
    state: &Arc<ServerState>,
    parts: &Parts,
    route: &str,
    body: &JsonObject,
    credential: Option<SecretString>,
) -> Result<AuthContext, StageFailure> {
    let Some(presented) = credential else {
        return Err(StageFailure::from(AuthenticationFailure::Missing));
    };
    let request_headers = safe_headers(Some(&parts.headers));
    let query = query_json(parts.uri.query());
    let method = parts.method.as_str().to_uppercase();
    let stage_request = RequestContext {
        route,
        method: Some(method.as_str()),
        headers: &request_headers,
        query: &query,
        body,
    };
    state
        .jwt_auth
        .install(state)
        .await
        .map_err(|failure| dispatch_failure(failure.as_ref()))?;
    let slot = &state.auth_backend_dispatch;
    let outcome = dispatch_jwt(
        JwtDispatch {
            token: presented,
            request: stage_request,
            database: slot.database,
        },
        &slot.ports(),
        &slot.settings,
    )
    .await
    .map_err(|failure| dispatch_failure(&failure))?;
    let Outcome::Authenticated(authenticated) = outcome;
    Ok(jwt_context(state, parts, &authenticated))
}

// The request principal LiteLLM resolves from the peer, the proxy headers and the authenticated key.
fn jwt_context(state: &ServerState, parts: &Parts, authenticated: &UserAPIKeyAuth) -> AuthContext {
    let peer_address = direct_peer(&parts.extensions);
    let principal_request = PrincipalRequest {
        peer: peer_address.as_deref(),
        scheme: "http",
        headers: &parts.headers,
        trusted_proxy_ranges: state.trusted_network.settings.trusted_proxy_ranges.as_ref(),
    };
    AuthContext {
        principal: resolve_request_principal(&principal_request, authenticated),
    }
}

// A dispatch failure is the same public auth_error answer as an unhandled backend error.
fn dispatch_failure(failure: &AuthFailure) -> StageFailure {
    StageFailure::Credential(
        CredentialStage::BackendDispatch,
        Box::new(as_proxy_exception(failure).exception().clone()),
    )
}

fn direct_peer(extensions: &Extensions) -> Option<String> {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connect_info| connect_info.0.ip().to_string())
}

pub struct BackendDispatchStep;

impl CredentialStep for BackendDispatchStep {
    const STAGE: CredentialStage = CredentialStage::BackendDispatch;
    type Rule = rule::BackendDispatchRule;
    type Input = CarriedStageInput;

    // The builder already dispatched this caller before the stage loop; the stage hands it on unchanged.
    fn stage_input(
        _request: &Request<Body>,
        authenticated: Option<&AuthContext>,
        _body: Option<&Bytes>,
    ) -> Result<StageInput, StageFailure> {
        let input = carried_stage_input(authenticated)?;
        Ok(StageInput::Credential(CredentialInput::BackendDispatch(
            Box::new(input),
        )))
    }

    // B052's run body hands that caller on
    fn run_stage(input: &CarriedStageInput) -> Result<AuthContext, StageFailure> {
        Ok(input.context.clone())
    }
}
