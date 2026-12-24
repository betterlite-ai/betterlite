use std::error::Error;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use betterlite_db::database_refresh::native::NativePool;
use betterlite_db::database_refresh_loop::minting::TokenMinter;
use betterlite_db::database_refresh_loop::serving::ServingLoop;
use betterlite_db::database_tokens::endpoint::IAMEndpoint;
use secrecy::SecretString;
use tokio::task::JoinError;

pub type RefreshFuture<'service> =
    Pin<Box<dyn Future<Output = Result<(), JoinError>> + Send + 'service>>;

pub type RecreateFuture<'service> =
    Pin<Box<dyn Future<Output = Result<(), CredentialError>> + Send + 'service>>;

// every minter brings its own error type, and the pools reach the app as trait objects, so the cause travels behind one handle
#[derive(Debug, Clone, thiserror::Error)]
#[error(transparent)]
pub struct CredentialError {
    pub source: Arc<dyn Error + Send + Sync>,
}

pub trait CredentialRefresh: Send + Sync {
    fn start(&self);
    fn stop(&self) -> RefreshFuture<'_>;
    fn recreate(&self) -> RecreateFuture<'_>;
}

impl<M, C> CredentialRefresh for ServingLoop<M, C>
where
    M: TokenMinter + 'static,
    C: Error + Send + Sync + 'static,
{
    fn start(&self) {
        Self::start(self);
    }

    fn stop(&self) -> RefreshFuture<'_> {
        Box::pin(Self::stop(self))
    }

    fn recreate(&self) -> RecreateFuture<'_> {
        Box::pin(async move {
            self.recreate_pool().await.map_err(|error| CredentialError {
                source: Arc::new(error),
            })
        })
    }
}

// PrismaClient.__init__ mints the reader's token before it builds the reader client
pub struct ReaderOpening {
    pub url: SecretString,
    pub iam_endpoint: Option<IAMEndpoint>,
    pub token_label: Option<&'static str>,
}

pub enum PoolSide {
    Writer { log_prefix: &'static str },
    Reader { iam_endpoint: Option<IAMEndpoint> },
}

// what NativeDatabase needs to open the pools and refresh each one's credentials
pub trait PoolCredentials: Send + Sync {
    fn reader_url(&self, configured: &SecretString) -> Result<ReaderOpening, CredentialError>;

    fn refresh(
        &self,
        pool: Arc<NativePool>,
        url: SecretString,
        side: PoolSide,
    ) -> Arc<dyn CredentialRefresh>;
}
