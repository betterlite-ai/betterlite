use betterlite_mcp::oauth_state::SealCipher;
use betterlite_mcp::oauth_state::sealed::{
    PassthroughCodeParts, seal_bridge_code, seal_passthrough_code,
};
use betterlite_mcp::oauth_state::state::OauthState;
use secrecy::ExposeSecret as _;

use super::super::reply::non_empty;

// a state carrying the signed-in user and the server seals a bridge code, a DCR state a passthrough one
pub(super) fn forwarded_code(code: &str, state: &OauthState, cipher: &dyn SealCipher) -> String {
    let user_id = non_empty(state.litellm_user_id.as_deref());
    let server_id = non_empty(state.mcp_server_id.as_deref());
    if let (Some(user_id), Some(server_id)) = (user_id, server_id) {
        return seal_bridge_code(
            code,
            user_id,
            server_id,
            state.oauth_nonce.as_deref(),
            cipher,
        );
    }
    let Some(client_id) = non_empty(state.dcr_client_id.as_deref()) else {
        return code.to_owned();
    };
    let Some(server_id) = server_id else {
        return code.to_owned();
    };
    let secret = state
        .dcr_client_secret
        .as_ref()
        .map(|secret| secret.0.expose_secret().as_str())
        .filter(|text| !text.is_empty());
    seal_passthrough_code(
        &PassthroughCodeParts {
            client_id,
            client_secret: secret,
            mcp_server_id: server_id,
            token_endpoint_auth_method: state.dcr_token_endpoint_auth_method,
            upstream_code: code,
        },
        cipher,
    )
}

mod tests;
