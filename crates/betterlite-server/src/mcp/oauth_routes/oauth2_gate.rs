use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::server_record::MCPServer;

pub(crate) struct Oauth2Rejection {
    pub(crate) message: String,
}

// _raise_if_not_oauth2: the client-forwarded modes relay the flow, and every other auth type has none to relay
pub(crate) fn ensure_oauth2(server: &MCPServer) -> Result<(), Oauth2Rejection> {
    match server.fields.auth_type {
        Some(MCPAuth::Oauth2 | MCPAuth::TruePassthrough | MCPAuth::OauthDelegate) => Ok(()),
        Some(auth_type) => Err(rejection(server, auth_type_text(auth_type))),
        None => Err(rejection(server, "None")),
    }
}

fn rejection(server: &MCPServer, auth_type: &str) -> Oauth2Rejection {
    let name = server
        .fields
        .server_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or(&server.fields.name);
    Oauth2Rejection {
        message: format!(
            "MCP server '{name}' does not use OAuth (auth_type={auth_type}). This server does not support the authorization-code flow; it has no client_id, authorize, token, or registration endpoint. Access is controlled by the server's configured auth_type and access groups"
        ),
    }
}

// the f-string prints a mixed-in enum member as the class name and the member name
const fn auth_type_text(auth_type: MCPAuth) -> &'static str {
    match auth_type {
        MCPAuth::None => "MCPAuth.none",
        MCPAuth::ApiKey => "MCPAuth.api_key",
        MCPAuth::BearerToken => "MCPAuth.bearer_token",
        MCPAuth::Basic => "MCPAuth.basic",
        MCPAuth::Authorization => "MCPAuth.authorization",
        MCPAuth::Oauth2 => "MCPAuth.oauth2",
        MCPAuth::AwsSigv4 => "MCPAuth.aws_sigv4",
        MCPAuth::Token => "MCPAuth.token",
        MCPAuth::Oauth2TokenExchange => "MCPAuth.oauth2_token_exchange",
        MCPAuth::Oauth2IdJag => "MCPAuth.oauth2_id_jag",
        MCPAuth::TruePassthrough => "MCPAuth.true_passthrough",
        MCPAuth::OauthDelegate => "MCPAuth.oauth_delegate",
    }
}

#[cfg(test)]
mod tests;
