use super::outbound_credentials::WallClock;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_user_credentials::list_user_oauth_credentials;
use betterlite_db::mcp_user_credentials::rows::CredentialRows;
use betterlite_db::mcp_user_credentials::store::get_user_oauth_credential;
use betterlite_db::mcp_user_credentials::types::{CredentialError, OAuthCredentialPayload};
use betterlite_db::oauth_token_resolution::ports::{
    TokenEndpointPost, TokenRequestBuilder, TokenServices,
};
use betterlite_db::oauth_token_resolution::resolve_valid_user_oauth_token as resolve_token;
use betterlite_db::oauth_token_resolution::{OauthBindingPort, TokenResolutionError};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::rest_access::user_tokens::UserTokenReads;
use betterlite_mcp::rest_access::user_tokens::token_server::TokenServerView;
use betterlite_mcp::server_record::MCPServer;
use lazy_rows::LazyRows;
use token_ports::{BindingView, BuilderView};
mod lazy_rows;
mod tests;
mod token_ports;

const MISSING_DATABASE: &str =
    "Database not connected. Connect a database to use OAuth2 MCP tools.";

pub struct TokenResolver<'deps, Binding, Builder, Post> {
    pub binding: &'deps Binding,
    pub builder: &'deps Builder,
    pub post: &'deps Post,
    pub clock: &'deps dyn WallClock,
    pub buffer_seconds: i64,
}

pub struct LiveRestReads<'deps, Rows, Binding, Builder, Post> {
    pub credentials: Option<&'deps Rows>,
    pub cipher: &'deps DbCipher,
    pub resolver: TokenResolver<'deps, Binding, Builder, Post>,
}

impl<Rows, Binding, Builder, Post> UserTokenReads
    for LiveRestReads<'_, Rows, Binding, Builder, Post>
where
    Rows: CredentialRows,
    Binding: OauthBindingPort<Server = MCPServer>,
    Builder: TokenRequestBuilder<MCPServer>,
    Post: TokenEndpointPost,
{
    async fn stored_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> Result<Option<OAuthCredentialPayload>, RestAccessError> {
        let rows = LazyRows(self.credentials);
        map_store(get_user_oauth_credential(&rows, self.cipher, user_id, server_id).await)
    }
    async fn user_credentials(
        &self,
        user_id: &str,
    ) -> Result<Vec<(String, OAuthCredentialPayload)>, RestAccessError> {
        let rows = LazyRows(self.credentials);
        map_credentials(list_user_oauth_credentials(&rows, self.cipher, user_id).await)
    }
    async fn valid_token(
        &self,
        user_id: &str,
        server: &MCPServer,
        credential: Option<OAuthCredentialPayload>,
    ) -> Result<Option<OAuthCredentialPayload>, RestAccessError> {
        // B4715 touches this optional database only when it persists and rereads a refreshed token.
        let rows = LazyRows(self.credentials);
        let services = TokenServices {
            store: &rows,
            cipher: self.cipher,
            binding: &BindingView {
                binding: self.resolver.binding,
            },
            builder: &BuilderView {
                builder: self.resolver.builder,
            },
            post: self.resolver.post,
            buffer_seconds: self.resolver.buffer_seconds,
        };
        map_resolution(
            resolve_token(
                &services,
                &TokenServerView { server },
                user_id,
                credential.as_ref(),
                self.resolver.clock.now(),
            )
            .await,
        )
    }
}

fn map_store<T>(result: Result<T, CredentialError>) -> Result<T, RestAccessError> {
    match result {
        Err(CredentialError::Table(
            McpTableError::Database(DbError::NoDbConnected)
            | McpTableError::Table(TableError::Database(DbError::NoDbConnected)),
        )) => Err(RestAccessError::Port(MISSING_DATABASE.to_owned())),
        Err(error) => Err(RestAccessError::Port(error.to_string())),
        Ok(value) => Ok(value),
    }
}

fn map_credentials(
    result: Result<Vec<OAuthCredentialPayload>, CredentialError>,
) -> Result<Vec<(String, OAuthCredentialPayload)>, RestAccessError> {
    let rows = map_store(result)?;
    Ok(rows
        .into_iter()
        .filter_map(|row| row.server_id.clone().map(|id| (id, row)))
        .collect())
}

fn map_resolution(
    result: Result<Option<OAuthCredentialPayload>, TokenResolutionError>,
) -> Result<Option<OAuthCredentialPayload>, RestAccessError> {
    match result {
        Ok(value) => Ok(value),
        Err(TokenResolutionError::Credential(error)) => map_store(Err(error)),
        Err(TokenResolutionError::Table(error)) => map_store(Err(CredentialError::Table(error))),
    }
}
