#![cfg(test)]

use betterlite_db::mcp_stored_contracts::MCPTokenEndpointAuthMethod;
use betterlite_db::mcp_stored_contracts::secret::StoredSecret;
use betterlite_mcp::oauth_state::sealed::{
    BRIDGE_CODE_PREFIX, PASSTHROUGH_CODE_PREFIX, open_bridge_code, open_passthrough_code,
};
use betterlite_mcp::oauth_state::state::OauthState;
use secrecy::{ExposeSecret as _, SecretString};

use super::forwarded_code;
use crate::mcp::oauth_browser::tests::support::{PlainCipher, oauth_state};

fn bridge_state() -> OauthState {
    let mut state = oauth_state("https://proxy.example.test", "s1");
    state.litellm_user_id = Some("user-1".to_owned());
    state.mcp_server_id = Some("server-1".to_owned());
    state
}

fn passthrough_state() -> OauthState {
    let mut state = oauth_state("https://proxy.example.test", "s1");
    state.dcr_client_id = Some("client-1".to_owned());
    state.mcp_server_id = Some("server-1".to_owned());
    state
}

#[test]
fn a_signed_in_state_seals_a_bridge_code() {
    let mut state = bridge_state();
    state.oauth_nonce = Some("nonce".to_owned());
    let code = forwarded_code("upstream", &state, &PlainCipher);
    assert!(code.starts_with(BRIDGE_CODE_PREFIX));
    let opened = open_bridge_code(&code, &PlainCipher).expect("the bridge code opens");
    assert_eq!(opened.litellm_user_id, "user-1");
    assert_eq!(opened.mcp_server_id, "server-1");
    assert_eq!(opened.oauth_nonce.as_deref(), Some("nonce"));
    assert_eq!(opened.upstream_code, "upstream");
}

#[test]
fn the_oauth_nonce_is_carried_verbatim_even_when_empty() {
    let mut empty = bridge_state();
    empty.oauth_nonce = Some(String::new());
    let opened = open_bridge_code(
        &forwarded_code("upstream", &empty, &PlainCipher),
        &PlainCipher,
    )
    .expect("the bridge code opens");
    assert_eq!(opened.oauth_nonce.as_deref(), Some(""));
    let absent = open_bridge_code(
        &forwarded_code("upstream", &bridge_state(), &PlainCipher),
        &PlainCipher,
    )
    .expect("the bridge code opens");
    assert_eq!(absent.oauth_nonce, None);
}

#[test]
fn a_dcr_state_seals_a_passthrough_code() {
    let mut state = passthrough_state();
    state.dcr_client_secret = Some(StoredSecret(SecretString::from("s3cret".to_owned())));
    state.dcr_token_endpoint_auth_method = Some(MCPTokenEndpointAuthMethod::ClientSecretPost);
    let code = forwarded_code("upstream", &state, &PlainCipher);
    assert!(code.starts_with(PASSTHROUGH_CODE_PREFIX));
    let opened = open_passthrough_code(&code, &PlainCipher).expect("the passthrough code opens");
    assert_eq!(opened.client_id, "client-1");
    assert_eq!(opened.mcp_server_id, "server-1");
    assert_eq!(
        opened.token_endpoint_auth_method,
        Some(MCPTokenEndpointAuthMethod::ClientSecretPost)
    );
    let secret = opened.client_secret.expect("the client secret is carried");
    assert_eq!(secret.0.expose_secret(), "s3cret");
}

#[test]
fn an_empty_client_secret_is_not_carried() {
    let mut state = passthrough_state();
    state.dcr_client_secret = Some(StoredSecret(SecretString::from(String::new())));
    let opened = open_passthrough_code(
        &forwarded_code("upstream", &state, &PlainCipher),
        &PlainCipher,
    )
    .expect("the passthrough code opens");
    assert!(opened.client_secret.is_none());
}

#[test]
fn a_bridge_state_wins_over_a_passthrough_state() {
    let mut state = bridge_state();
    state.dcr_client_id = Some("client-1".to_owned());
    let code = forwarded_code("upstream", &state, &PlainCipher);
    assert!(code.starts_with(BRIDGE_CODE_PREFIX));
}

#[test]
fn a_state_without_a_client_or_user_keeps_the_raw_code() {
    let state = oauth_state("https://proxy.example.test", "s1");
    assert_eq!(forwarded_code("upstream", &state, &PlainCipher), "upstream");
}

#[test]
fn a_dcr_state_without_a_server_keeps_the_raw_code() {
    let mut state = oauth_state("https://proxy.example.test", "s1");
    state.dcr_client_id = Some("client-1".to_owned());
    assert_eq!(forwarded_code("upstream", &state, &PlainCipher), "upstream");
}
