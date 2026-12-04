use axum::http::StatusCode;
use betterlite_db::mcp_stored_contracts::MCPTokenEndpointAuthMethod;
use betterlite_mcp::credential_contracts::token_endpoint_auth::TokenEndpointClientAuth;
use betterlite_mcp::oauth_resource::resource_identity::{
    UpstreamServer, build_upstream_token_request,
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;

use crate::mcp::dcr_flows::CredentialSource;
use crate::mcp::oauth_routes::ports::{FlowError, TokenArgs};

// _token_credential_source: the server row's own client_id means the gateway presents its credentials.
#[must_use]
pub(crate) fn credential_source(server: &MCPServer) -> CredentialSource {
    let stored = server
        .fields
        .client_id
        .as_deref()
        .is_some_and(|client_id| !client_id.is_empty());
    if stored {
        CredentialSource::GatewayStored
    } else {
        CredentialSource::CallerSupplied
    }
}

// The id, secret and token-endpoint auth method from one source, then B4654's body and headers.
pub(crate) fn client_auth(
    server: &MCPServer,
    args: &TokenArgs<'_>,
) -> Result<TokenEndpointClientAuth, FlowError> {
    let stored_client = server
        .fields
        .client_id
        .as_deref()
        .filter(|client_id| !client_id.is_empty());
    let client_id = stored_client.unwrap_or(args.client_id);
    let client_secret = stored_client.map_or_else(
        || args.client_secret.cloned(),
        |_client_id| {
            server
                .fields
                .client_secret
                .as_ref()
                .map(|credential| credential.0.0.clone())
        },
    );
    let auth_method = stored_client.map_or_else(
        || {
            // ast-grep-ignore: no-long-names - the token argument struct carries LiteLLM's keyword name
            args.client_token_endpoint_auth_method.or_else(|| {
                server
                    .fields
                    .token_endpoint_auth_method
                    .map(auth_method_text)
            })
        },
        |_client_id| {
            server
                .fields
                .token_endpoint_auth_method
                .map(auth_method_text)
        },
    );
    build_upstream_token_request(
        &UpstreamServer {
            upstream_resource: server.fields.upstream_resource.as_deref(),
            url: server.fields.url.as_deref(),
            server_id: &server.fields.server_id,
        },
        auth_method,
        Some(client_id),
        client_secret.as_ref(),
    )
    .map_err(|error| FlowError {
        status: StatusCode::BAD_REQUEST,
        detail: Json::Text(error.to_string()),
    })
}

const fn auth_method_text(method: MCPTokenEndpointAuthMethod) -> &'static str {
    match method {
        MCPTokenEndpointAuthMethod::ClientSecretBasic => "client_secret_basic",
        MCPTokenEndpointAuthMethod::ClientSecretPost => "client_secret_post",
    }
}

mod tests;
