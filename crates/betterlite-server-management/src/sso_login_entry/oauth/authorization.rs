use super::super::cookie::{SSO_STATE_COOKIE, state_cookie};
use super::super::response;
use crate::saml_entrypoints::error::internal_error;
use crate::sso_pkce::VerifierEntropy;
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE;
use betterlite_auth::oauth_client::OAuthClient;
use betterlite_auth::oauth_client::authorization::{AuthorizationRequest, authorization_url};
use url::Url;

const STATE_RANDOM_BYTES: usize = 48;

pub(super) fn authorization_redirect(
    client: &OAuthClient,
    endpoint: &str,
    entropy: &dyn VerifierEntropy,
    cli_state: Option<&str>,
) -> Result<Response, Box<Response>> {
    let generated;
    let state_value = match cli_state {
        Some(cli) => cli,
        None => {
            generated = random_state(entropy)?;
            &generated
        }
    };
    let url = authorization_url_for(client, endpoint, state_value)?;
    let cookie = state_cookie(
        SSO_STATE_COOKIE,
        state_value,
        None,
        !client.allow_insecure_http,
    );
    Ok(response::redirect(url.as_str(), &[cookie]))
}

pub(super) fn authorization_url_for(
    client: &OAuthClient,
    endpoint: &str,
    state_value: &str,
) -> Result<Url, Box<Response>> {
    authorization_url(
        client,
        &AuthorizationRequest {
            endpoint: endpoint.to_owned(),
            state: Some(state_value.to_owned()),
            redirect_uri: None,
            extra_params: Vec::new(),
        },
    )
    .map_err(|error| Box::new(response::oauth_shape(error.response(), &error.to_string())))
}

// fastapi_sso's get_login_redirect(state=None) uses the state __enter__ generated from the OS entropy
fn random_state(entropy: &dyn VerifierEntropy) -> Result<String, Box<Response>> {
    let mut bytes = [0_u8; STATE_RANDOM_BYTES];
    entropy
        .fill(&mut bytes)
        .map_err(|_error| Box::new(internal_error()))?;
    Ok(URL_SAFE.encode(bytes))
}
