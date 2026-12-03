use betterlite_mcp::oauth_state::SealCipher;
use betterlite_mcp::oauth_state::sealed::{BridgeAuthorizationCode, open_bridge_code};
use betterlite_mcp::server_record::MCPServer;
use secrecy::ExposeSecret as _;

use super::authorize::enforce_mode;
use super::{
    AuthFlows, BridgeMint, GrantContext, GrantPrep, PreparedGrant, bad_request, forbidden,
    oauth_error_reply,
};
use crate::mcp::dcr_flows::shared::bridge_relays_registration;
use crate::mcp::oauth_routes::ports::FlowError;

// The client's code with the sealed durable grant it opened to, when it is a gateway bridge code.
struct OpenedCode {
    code: String,
    identity: Option<BridgeAuthorizationCode>,
}

impl<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
    AuthFlows<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
where
    Bridge: BridgeMint,
{
    // The authorization_code arm (L1152-L1205), whose mint is prepared before the single-use code is spent.
    pub(crate) async fn prepare_code_grant(
        &self,
        context: &GrantContext<'_>,
    ) -> Result<GrantPrep, FlowError> {
        let Some(code) = context.args.code.filter(|value| !value.is_empty()) else {
            return Err(bad_request("code is required for authorization_code grant"));
        };
        let opened = open_code(context.server, self.cipher.as_ref(), code)?;
        if enforce_mode(context.server) {
            verify_binding_request(context, opened.identity.as_ref())?;
        }
        let redirect_uri = upstream_redirect_uri(context)?;
        let token_data = code_token_data(context, opened.code, &redirect_uri);
        let is_bridge = context.server.is_oauth_delegate() && context.server.is_dcr_bridge();
        let mut mint_ready = None;
        if is_bridge {
            match self
                .bridge
                .prepare_mint(
                    context.args.request,
                    context.server,
                    opened.identity.as_ref(),
                )
                .await
            {
                Ok(ready) => mint_ready = Some(ready),
                Err(error) => return Ok(GrantPrep::Reply(oauth_error_reply(&error))),
            }
        }
        Ok(GrantPrep::Ready(PreparedGrant {
            token_data,
            refresh_ownership: None,
            bridge_identity: opened.identity,
            mint_ready,
            refresh_scope: None,
            is_bridge,
        }))
    }
}

// A raw upstream code opens to nothing and is used as is; a sealed code must belong to this server.
fn open_code(
    server: &MCPServer,
    cipher: &dyn SealCipher,
    code: &str,
) -> Result<OpenedCode, FlowError> {
    let Some(identity) = open_bridge_code(code, cipher) else {
        return Ok(OpenedCode {
            code: code.to_owned(),
            identity: None,
        });
    };
    if identity.mcp_server_id != server.fields.server_id {
        return Err(bad_request(
            "Authorization code was issued for a different MCP server",
        ));
    }
    Ok(OpenedCode {
        code: identity.upstream_code.clone(),
        identity: Some(identity),
    })
}

// The sealed identity and nonce, the presented user and the verifier must all line up before the exchange.
fn verify_binding_request(
    context: &GrantContext<'_>,
    identity: Option<&BridgeAuthorizationCode>,
) -> Result<(), FlowError> {
    let Some(identity) = identity else {
        return Err(forbidden("oauth_identity_binding_failed"));
    };
    let nonce = identity
        .oauth_nonce
        .as_deref()
        .filter(|nonce| !nonce.is_empty());
    if nonce.is_none() {
        return Err(forbidden("oauth_identity_binding_failed"));
    }
    if context
        .request_user_id
        .is_some_and(|user_id| user_id != identity.litellm_user_id.as_str())
    {
        return Err(forbidden("oauth_principal_mismatch"));
    }
    if context
        .args
        .code_verifier
        .filter(|value| !value.is_empty())
        .is_none()
    {
        return Err(forbidden("oauth_identity_binding_failed"));
    }
    Ok(())
}

// A relay keeps the client's own redirect_uri; every other server sends the gateway callback.
fn upstream_redirect_uri(context: &GrantContext<'_>) -> Result<String, FlowError> {
    let relayed = context.args.redirect_uri.filter(|value| !value.is_empty());
    if bridge_relays_registration(context.server) {
        let Some(redirect_uri) = relayed else {
            return Err(bad_request(
                "redirect_uri is required for the authorization_code grant on this server; \
                 send the same redirect_uri used on the authorization request",
            ));
        };
        return Ok(redirect_uri.to_owned());
    }
    Ok(format!("{}/callback", context.request_base_url))
}

fn code_token_data(
    context: &GrantContext<'_>,
    code: String,
    redirect_uri: &str,
) -> Vec<(String, String)> {
    let mut token_data = vec![
        ("grant_type".to_owned(), "authorization_code".to_owned()),
        ("code".to_owned(), code),
        ("redirect_uri".to_owned(), redirect_uri.to_owned()),
    ];
    for (key, value) in &context.token_request.body {
        token_data.push((key.clone(), value.expose_secret().to_owned()));
    }
    if let Some(verifier) = context.args.code_verifier.filter(|value| !value.is_empty()) {
        token_data.push(("code_verifier".to_owned(), verifier.to_owned()));
    }
    token_data
}

mod tests;
