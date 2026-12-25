use super::HeaderInput;
use crate::mcp::upstream_auth::AuthError;
use crate::mcp::upstream_auth::tokens::extract_subject_token;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::outbound_credentials::adapter::challenge::raise_token_exchange_challenge;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::errors::HttpException;

#[derive(Debug, thiserror::Error)]
pub enum SubjectError {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error("Missing or invalid subject token; authenticate with the IdP and retry")]
    Challenge(HttpException),
}

pub struct SubjectScope<'request> {
    pub server: Option<&'request MCPServer>,
    pub requested: Option<&'request MCPServer>,
    pub allowed: &'request [MCPServer],
    pub root_path: &'request str,
    pub scalar_root_path: &'request str,
}

pub fn challenge_missing_subject(
    scope: &SubjectScope<'_>,
    input: &HeaderInput<'_>,
) -> Result<(), SubjectError> {
    let Some(server) = scope.server else {
        return Ok(());
    };
    if server.fields.auth_type != Some(MCPAuth::Oauth2TokenExchange) {
        return Ok(());
    }
    if scope
        .requested
        .is_some_and(|requested| requested.fields.server_id != server.fields.server_id)
    {
        return Ok(());
    }
    if !scope
        .allowed
        .iter()
        .any(|allowed| allowed.fields.server_id == server.fields.server_id)
    {
        return Ok(());
    }
    if extract_subject_token(input.oauth, input.raw, input.auth)?.is_some() {
        return Ok(());
    }
    Err(SubjectError::Challenge(raise_token_exchange_challenge(
        server,
        scope.root_path,
        scope.scalar_root_path,
        None,
    )))
}
