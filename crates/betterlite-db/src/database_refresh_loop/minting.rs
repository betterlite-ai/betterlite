use std::convert::Infallible;
use std::error::Error;
use std::sync::Arc;

use secrecy::{ExposeSecret as _, SecretString};

use crate::database_tokens::endpoint::IAMEndpoint;
use crate::database_tokens::provider::AzureProviderFactory;
use crate::database_tokens::strategy::{
    DatabaseTokenAuth, DatabaseTokenError, mint_database_token,
};
use crate::database_url_policy::query::{add_missing_query_params, token_refresh_params_from_url};
use crate::database_url_policy::url_codec::UrlSplitError;

// Tests inject a minter so a refresh needs no AWS credential; the production one wraps B712.
pub trait TokenMinter: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn token(&self, endpoint: &IAMEndpoint) -> Result<Option<SecretString>, Self::Error>;
}

#[derive(Debug, thiserror::Error)]
pub enum BlockingMintError<Error>
where
    Error: std::error::Error + Send + Sync + 'static,
{
    #[error("the blocking database token mint task failed")]
    Join(#[source] tokio::task::JoinError),
    #[error("the database token could not be minted")]
    Mint(#[source] Error),
}

pub async fn mint_blocking<Minter>(
    minter: Arc<Minter>,
    endpoint: IAMEndpoint,
) -> Result<Option<SecretString>, BlockingMintError<Minter::Error>>
where
    Minter: TokenMinter + 'static,
{
    tokio::task::spawn_blocking(move || minter.token(&endpoint))
        .await
        .map_err(BlockingMintError::Join)?
        .map_err(BlockingMintError::Mint)
}

// one minter serves the writer's and the reader's refresh loops
impl<Minter> TokenMinter for Arc<Minter>
where
    Minter: TokenMinter,
{
    type Error = Minter::Error;

    fn token(&self, endpoint: &IAMEndpoint) -> Result<Option<SecretString>, Self::Error> {
        Minter::token(self, endpoint)
    }
}

// a deployment without token auth: its loops never start and a recreate reuses the configured URL
pub struct NoTokenMinter;

impl TokenMinter for NoTokenMinter {
    type Error = Infallible;

    fn token(&self, _endpoint: &IAMEndpoint) -> Result<Option<SecretString>, Infallible> {
        Ok(None)
    }
}

pub struct DatabaseTokenMinter<Factory>
where
    Factory: AzureProviderFactory,
{
    pub auth: Option<DatabaseTokenAuth<Factory>>,
}

impl<Factory> TokenMinter for DatabaseTokenMinter<Factory>
where
    Factory: AzureProviderFactory,
{
    type Error = DatabaseTokenError<Factory::Error>;

    fn token(&self, endpoint: &IAMEndpoint) -> Result<Option<SecretString>, Self::Error> {
        let Some(auth) = &self.auth else {
            return Ok(None);
        };
        mint_database_token(auth, endpoint).map(Some)
    }
}

// The old URL is parsed as it stands: only the refresh allowlist follows the new token URL.
pub fn assemble_refresh_url(
    endpoint: &IAMEndpoint,
    token: &SecretString,
    previous: Option<&SecretString>,
) -> Result<SecretString, UrlSplitError> {
    let assembled = endpoint.build_url(token.expose_secret());
    let params = token_refresh_params_from_url(previous.map_or("", |url| url.expose_secret()))?;
    add_missing_query_params(&assembled, &params).map(SecretString::from)
}
