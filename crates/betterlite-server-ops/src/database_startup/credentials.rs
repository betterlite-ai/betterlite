use std::convert::Infallible;
use std::sync::Arc;

use betterlite_db::database_refresh::generation::token_label;
use betterlite_db::database_refresh::native::NativePool;
use betterlite_db::database_refresh_loop::clock::{RefreshClock, SystemClock};
use betterlite_db::database_refresh_loop::endpoint::WriterEndpoint;
use betterlite_db::database_refresh_loop::lifecycle::RefreshLoopConfig;
use betterlite_db::database_refresh_loop::minting::{
    NoTokenMinter, TokenMinter, assemble_refresh_url,
};
use betterlite_db::database_refresh_loop::serving::{ServingLoop, ServingSettings};
use betterlite_db::database_replica::lifecycle::ReaderRecreateError;
use betterlite_db::database_tokens::endpoint::parse_iam_endpoint_from_url;
use betterlite_db::database_tokens::expiry::TokenAuthKind;
use betterlite_db::database_urls::settings::DEFAULT_POSTGRES_PORT;
use secrecy::{ExposeSecret as _, SecretString};

use super::refresh::{
    CredentialError, CredentialRefresh, PoolCredentials, PoolSide, ReaderOpening,
};

// A pooled writer URL turns token auth off for the writer only, so each side keeps its own kind.
pub struct MintedCredentials<Minter> {
    pub minter: Arc<Minter>,
    pub writer_token_auth: Option<TokenAuthKind>,
    pub reader_token_auth: Option<TokenAuthKind>,
    pub writer_endpoint: WriterEndpoint,
    pub clock: Arc<dyn RefreshClock>,
}

impl MintedCredentials<NoTokenMinter> {
    // both token switches off: no refresh task ever runs, and a recreate reopens each pool on its configured URL
    #[must_use]
    pub fn without_tokens() -> Self {
        Self {
            minter: Arc::new(NoTokenMinter),
            writer_token_auth: None,
            reader_token_auth: None,
            writer_endpoint: WriterEndpoint {
                host: None,
                port: DEFAULT_POSTGRES_PORT.to_owned(),
                user: None,
                name: None,
                schema: None,
            },
            clock: Arc::new(SystemClock),
        }
    }
}

impl<Minter> PoolCredentials for MintedCredentials<Minter>
where
    Minter: TokenMinter + 'static,
{
    fn reader_url(&self, configured: &SecretString) -> Result<ReaderOpening, CredentialError> {
        let Some(kind) = self.reader_token_auth else {
            return Ok(ReaderOpening {
                url: configured.clone(),
                iam_endpoint: None,
                token_label: None,
            });
        };
        let label = token_label(Some(kind));
        let endpoint =
            parse_iam_endpoint_from_url(configured.expose_secret()).map_err(|error| {
                CredentialError {
                    source: Arc::new(error),
                }
            })?;
        let minted = self
            .minter
            .token(&endpoint)
            .map_err(|error| CredentialError {
                source: Arc::new(error),
            })?;
        let token = minted.ok_or_else(|| CredentialError {
            source: Arc::new(ReaderRecreateError::<Infallible>::FreshTokenMissing { label }),
        })?;
        let url = assemble_refresh_url(&endpoint, &token, Some(configured)).map_err(|error| {
            CredentialError {
                source: Arc::new(error),
            }
        })?;
        Ok(ReaderOpening {
            url,
            iam_endpoint: Some(endpoint),
            token_label: Some(label),
        })
    }

    fn refresh(
        &self,
        pool: Arc<NativePool>,
        url: SecretString,
        side: PoolSide,
    ) -> Arc<dyn CredentialRefresh> {
        let (log_prefix, token_auth, iam_endpoint) = match side {
            PoolSide::Writer { log_prefix } => (log_prefix, self.writer_token_auth, None),
            PoolSide::Reader { iam_endpoint } => ("[reader]", self.reader_token_auth, iam_endpoint),
        };
        let settings = ServingSettings {
            log_prefix: log_prefix.to_owned(),
            token_auth,
            url,
            iam_endpoint,
        };
        let config = RefreshLoopConfig {
            writer_endpoint: self.writer_endpoint.clone(),
            minter: Arc::clone(&self.minter),
            clock: Arc::clone(&self.clock),
        };
        Arc::new(ServingLoop::<Arc<Minter>, Infallible>::serving(
            pool, settings, config,
        ))
    }
}
