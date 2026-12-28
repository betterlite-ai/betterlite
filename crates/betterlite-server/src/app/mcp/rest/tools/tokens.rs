use super::Ports;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp_stored_contracts::MCPTokenEndpointAuthMethod as Method;
use betterlite_db::mcp_user_credentials::types::OAuthCredentialPayload as Payload;
use betterlite_db::oauth_token_resolution::TOKEN_EXPIRY_BUFFER_SECONDS;
use betterlite_db::oauth_token_resolution::ports::{
    TokenEndpointPost, TokenRequest, TokenRequestBuilder, TokenResponse,
};
use betterlite_mcp::{
    credential_contracts::token_endpoint_auth::TokenEndpointAuthConfigError,
    oauth_resource::resource_identity::{UpstreamServer, build_upstream_token_request},
    rest_access::{error::RestAccessError as Error, user_tokens::UserTokenReads},
    server_record::MCPServer,
};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::mcp::ops_auth::byok::DatabaseRead;
use betterlite_server_mcp::mcp::outbound_credentials::SystemWallClock;
use betterlite_server_mcp::mcp::outbound_credentials::authz_code_refresher::ports::TokenEndpointPost as _;
use betterlite_server_mcp::mcp::rest_reads::{LiveRestReads, TokenResolver};
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
impl TokenRequestBuilder<MCPServer> for Ports {
    type Error = TokenEndpointAuthConfigError;
    fn token_request(&self, server: &MCPServer) -> Result<TokenRequest, Self::Error> {
        let fields = &server.fields;
        let target = UpstreamServer {
            upstream_resource: fields.upstream_resource.as_deref(),
            url: fields.url.as_deref(),
            server_id: &fields.server_id,
        };
        let method = fields.token_endpoint_auth_method.map(|value| match value {
            Method::ClientSecretBasic => "client_secret_basic",
            Method::ClientSecretPost => "client_secret_post",
        });
        let secret = fields.client_secret.as_ref().map(|value| &value.0.0);
        let auth =
            build_upstream_token_request(&target, method, fields.client_id.as_deref(), secret)?;
        Ok(TokenRequest {
            headers: auth.headers,
            body: auth.body,
        })
    }
}
type Secrets = BTreeMap<String, SecretString>;
impl TokenEndpointPost for Ports {
    type Error = Error;
    async fn post_token(
        &self,
        url: &str,
        headers: &Secrets,
        form: &Secrets,
    ) -> Result<TokenResponse, Error> {
        let reveal = |values: &Secrets| {
            values
                .iter()
                .map(|(key, value)| (key.clone(), value.expose_secret().to_owned()))
                .collect()
        };
        let post = &self.mcp.tokens.credentials.post;
        post.post_form(url, &reveal(form), &reveal(headers))
            .await
            .ok_or_else(|| Error::Port("MCP OAuth refresh failed".to_owned()))
    }
}

pub(super) fn rows(ports: &Ports) -> Result<Option<McpTableStore<'_>>, Error> {
    let Some(stores) = &ports.mcp.tokens.credentials.stores else {
        return Ok(None);
    };
    let publish = redis_config_change_publisher(None);
    McpTableStore::new(Some(stores.client()), publish)
        .map(Some)
        .map_err(|error| Error::Port(error.to_string()))
}
fn reads<'call>(
    ports: &'call Ports,
    credentials: Option<&'call McpTableStore<'_>>,
) -> impl UserTokenReads + 'call {
    let tokens = &ports.mcp.tokens;
    LiveRestReads {
        credentials,
        cipher: &tokens.credentials.cipher,
        resolver: TokenResolver {
            binding: tokens.binding.as_ref(),
            builder: ports,
            post: ports,
            clock: &SystemWallClock,
            buffer_seconds: TOKEN_EXPIRY_BUFFER_SECONDS,
        },
    }
}
impl UserTokenReads for Ports {
    async fn stored_credential(&self, user: &str, id: &str) -> Result<Option<Payload>, Error> {
        let store = rows(self)?;
        reads(self, store.as_ref())
            .stored_credential(user, id)
            .await
    }
    async fn user_credentials(&self, user: &str) -> Result<Vec<(String, Payload)>, Error> {
        let store = rows(self)?;
        reads(self, store.as_ref()).user_credentials(user).await
    }
    async fn valid_token(
        &self,
        user: &str,
        server: &MCPServer,
        credential: Option<Payload>,
    ) -> Result<Option<Payload>, Error> {
        let store = rows(self)?;
        Box::pin(reads(self, store.as_ref()).valid_token(user, server, credential)).await
    }
}

pub(super) type Database<'a> = DatabaseRead<'a, McpTableStore<'a>>;
pub(super) fn database<'a>(
    ports: &'a Ports,
    store: Option<&'a McpTableStore<'a>>,
) -> Option<Database<'a>> {
    store.map(|rows| DatabaseRead {
        rows,
        cipher: &ports.mcp.core.registry.parts.cipher,
    })
}
