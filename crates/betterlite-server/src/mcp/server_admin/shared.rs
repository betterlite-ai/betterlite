use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::managed_resource_rows::mcp::{McpOAuth2Flow, McpServerTable};
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_db::model_secrets::DEFAULT_USER_ID;
use betterlite_db::postgres_store::session::PostgresStore;
// ast-grep-ignore: no-long-names - LiteLLM's name for the ID-JAG warning, which B4716 owns
use betterlite_mcp::server_payload::rules::warn_if_id_jag_server_outruns_sso as id_jag_warning;
use betterlite_mcp::server_record::OAuth2Flow;

use crate::mcp::admin_credential_view::redact_mcp_credentials;
use crate::mcp::management_access::get_prisma_client_or_throw;
use crate::sso_identity_bridge::provider::id_jag_assertion_capture_gap;

use super::AdminError;
use super::ServerAdmin;

// Admin means the role is exactly PROXY_ADMIN; PROXY_ADMIN_VIEW_ONLY is not enough for any of these routes
pub(crate) fn is_admin(auth: &UserAPIKeyAuth) -> bool {
    let identity = key_identity(auth);
    let role = identity.user_role;
    role == Some(UserRole::ProxyAdmin)
}

// LiteLLM's touched_by: the caller's user_id, or LITELLM_PROXY_ADMIN_NAME when it is absent or empty
pub(crate) fn touched_by(auth: &UserAPIKeyAuth) -> String {
    let user_id = key_identity(auth).user_id;
    user_id
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_USER_ID.to_owned())
}

// The role text LiteLLM's f-string prints: the role's value, or None when the key carries no role
pub(crate) fn role_text(role: Option<UserRole>) -> String {
    match role {
        Some(value) => value.to_string(),
        None => String::from("None"),
    }
}

// The wire text of a stored auth_type, which is also the string form LiteLLM's models hold
pub(crate) const fn auth_text(auth: MCPAuth) -> &'static str {
    match auth {
        MCPAuth::None => "none",
        MCPAuth::ApiKey => "api_key",
        MCPAuth::BearerToken => "bearer_token",
        MCPAuth::Basic => "basic",
        MCPAuth::Authorization => "authorization",
        MCPAuth::Oauth2 => "oauth2",
        MCPAuth::AwsSigv4 => "aws_sigv4",
        MCPAuth::Token => "token",
        MCPAuth::Oauth2TokenExchange => "oauth2_token_exchange",
        MCPAuth::Oauth2IdJag => "oauth2_id_jag",
        MCPAuth::TruePassthrough => "true_passthrough",
        MCPAuth::OauthDelegate => "oauth_delegate",
    }
}

// Python's repr of the stored auth_type in the dcr_bridge error text: 'oauth2' or None
pub(crate) fn auth_repr(auth: Option<MCPAuth>) -> String {
    match auth {
        Some(value) => format!("'{}'", auth_text(value)),
        None => String::from("None"),
    }
}

pub(crate) const fn registry_flow(flow: McpOAuth2Flow) -> OAuth2Flow {
    match flow {
        McpOAuth2Flow::ClientCredentials => OAuth2Flow::ClientCredentials,
        McpOAuth2Flow::AuthorizationCode => OAuth2Flow::AuthorizationCode,
    }
}

// LiteLLM's get_prisma_client_or_throw: the handle is only checked for presence, the store owns the reads
pub(crate) fn require_database(
    database: Option<&PostgresStore>,
    message: &str,
) -> Result<(), AdminError> {
    let _database = get_prisma_client_or_throw(database, message)?;
    Ok(())
}

// The response row: credentials redacted for the admin form, under a read guard of the registry
pub(crate) async fn redacted_row(
    state: &ServerAdmin,
    server: &McpServerTable,
) -> Result<McpServerTable, AdminError> {
    let public_ids = state.public_servers.get().await;
    let registry = state.registry.read().await;
    redact_mcp_credentials(server, &registry, &public_ids).map_err(AdminError::Redaction)
}

// B4716's ID-JAG warning for a freshly written row, with B1617's capture gap as its input
pub(crate) fn warn_outruns_sso(state: &ServerAdmin, server: &McpServerTable) {
    let gap = id_jag_assertion_capture_gap(&state.sso);
    id_jag_warning(
        Some(server.server_id.as_str()),
        server.auth_type.map(auth_text),
        gap.as_deref(),
    );
}
