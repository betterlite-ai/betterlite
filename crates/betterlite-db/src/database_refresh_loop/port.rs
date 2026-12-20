use std::error::Error;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use secrecy::{ExposeSecret, SecretString};
use tokio::task::JoinError;

use crate::database_refresh::access::{RefreshFuture, RefreshTrigger};
use crate::database_refresh::endpoint::DatabaseUrlSlot;
use crate::database_refresh::generation::PoolGeneration;
use crate::database_refresh::handle::PoolProvider;
use crate::database_refresh::replacement::ReplacementError;
use crate::database_tokens::endpoint::IAMEndpoint;
use crate::database_tokens::expiry::{ExpiryError, TokenAuthKind};
use crate::database_url_policy::url_codec::UrlSplitError;

use super::clock::RefreshClock;
use super::endpoint::{WriterEndpoint, WriterEndpointError};
use super::minting::{BlockingMintError, TokenMinter, assemble_refresh_url, mint_blocking};
use super::schedule::{
    self, RefreshQuery, RefreshSchedule, is_token_expired, token_refresh_not_needed,
};
use super::target::RefreshTarget;

pub type RefreshGeneration<P, M, C> = PoolGeneration<P, RefreshPort<P, M, C>, C>;

pub type SharedTarget<P, C> = Arc<dyn RefreshTarget<<P as PoolProvider>::Error, C>>;

type RefreshLink<P, C> = Mutex<Option<Weak<dyn RefreshTarget<<P as PoolProvider>::Error, C>>>>;

type Attached<P, M, C> = Result<SharedTarget<P, C>, RefreshPortError<P, M, C>>;

pub type RefreshPortError<P, M, C> =
    RefreshError<<P as PoolProvider>::Error, C, <M as TokenMinter>::Error>;

pub struct RefreshPortConfig<Minter> {
    pub auth_kind: Option<TokenAuthKind>,
    pub writer_endpoint: WriterEndpoint,
    pub iam_endpoint: Option<IAMEndpoint>,
    pub url: DatabaseUrlSlot,
    pub clock: Arc<dyn RefreshClock>,
    pub minter: Minter,
}

#[derive(Debug, thiserror::Error)]
pub enum RefreshError<PoolError, CallbackError, MintError>
where
    PoolError: Error + Send + Sync + 'static,
    CallbackError: Error + Send + Sync + 'static,
    MintError: Error + Send + Sync + 'static,
{
    #[error(transparent)]
    Endpoint(#[from] WriterEndpointError),
    #[error("the database token could not be minted")]
    Mint {
        #[source]
        source: MintError,
    },
    #[error("the blocking database token mint task failed")]
    MintJoin {
        #[source]
        source: JoinError,
    },
    #[error("the blocking database token mint task returned no result")]
    MintMissing,
    #[error("the refreshed database URL could not be assembled")]
    Url {
        #[source]
        source: UrlSplitError,
    },
    #[error("the database token expiration could not be read")]
    Expiry {
        #[source]
        source: ExpiryError,
    },
    #[error("the database pool replacement failed")]
    Replace {
        #[source]
        source: ReplacementError<PoolError, CallbackError>,
    },
    #[error("the database refresh port is not attached to a pool generation")]
    Detached,
}

pub struct RefreshPort<P, M, C>
where
    P: PoolProvider + 'static,
    M: TokenMinter + 'static,
    C: Error + Send + Sync + 'static,
{
    minter: Arc<M>,
    auth_kind: Option<TokenAuthKind>,
    writer_endpoint: WriterEndpoint,
    iam_endpoint: Option<IAMEndpoint>,
    pub(crate) url: DatabaseUrlSlot,
    clock: Arc<dyn RefreshClock>,
    pub(super) target: RefreshLink<P, C>,
}

// The replacement publishes the candidate before and independently of this snapshot.
struct UrlRestore<'slot> {
    slot: &'slot DatabaseUrlSlot,
    previous: Option<SecretString>,
    armed: bool,
}

impl Drop for UrlRestore<'_> {
    fn drop(&mut self) {
        if self.armed {
            drop(self.slot.publish(self.previous.take()));
        }
    }
}

impl<P, M, C> RefreshPort<P, M, C>
where
    P: PoolProvider + 'static,
    M: TokenMinter + 'static,
    C: Error + Send + Sync + 'static,
{
    #[must_use]
    pub fn new(config: RefreshPortConfig<M>) -> Self {
        Self {
            minter: Arc::new(config.minter),
            auth_kind: config.auth_kind,
            writer_endpoint: config.writer_endpoint,
            iam_endpoint: config.iam_endpoint,
            url: config.url,
            clock: config.clock,
            target: Mutex::new(None),
        }
    }

    fn attached(&self) -> Attached<P, M, C> {
        let target = self
            .target
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        target
            .and_then(|weak| weak.upgrade())
            .ok_or(RefreshError::Detached)
    }

    pub(crate) fn schedule(&self) -> Result<RefreshSchedule, ExpiryError> {
        let current = self.url.snapshot();
        let query = RefreshQuery {
            kind: self.auth_kind,
            token_url: current.as_ref().map(ExposeSecret::expose_secret),
            now: self.clock.now().naive_utc(),
        };
        schedule::seconds_until_refresh(&query)
    }

    fn mint_and_publish(
        &self,
    ) -> Result<Option<SecretString>, RefreshError<P::Error, C, M::Error>> {
        if self.auth_kind.is_none() {
            return Ok(None);
        }
        let endpoint = self.endpoint()?;
        let token = self
            .minter
            .token(&endpoint)
            .map_err(|source| RefreshError::Mint { source })?;
        self.publish_minted(Some(endpoint), Ok(token))
    }

    pub(super) async fn mint_and_publish_blocking(
        &self,
    ) -> Result<Option<SecretString>, RefreshError<P::Error, C, M::Error>> {
        let endpoint = self.auth_kind.map(|_| self.endpoint()).transpose()?;
        let minted = self.mint_blocking(endpoint.as_ref()).await;
        self.publish_minted(endpoint, minted)
    }

    async fn mint_blocking(
        &self,
        endpoint: Option<&IAMEndpoint>,
    ) -> Result<Option<SecretString>, RefreshError<P::Error, C, M::Error>> {
        let Some(target) = endpoint else {
            return Ok(None);
        };
        mint_blocking(Arc::clone(&self.minter), target.clone())
            .await
            .map_err(|error| match error {
                BlockingMintError::Join(source) => RefreshError::MintJoin { source },
                BlockingMintError::Missing => RefreshError::MintMissing,
                BlockingMintError::Mint(source) => RefreshError::Mint { source },
            })
    }

    fn publish_minted(
        &self,
        endpoint: Option<IAMEndpoint>,
        minted: Result<Option<SecretString>, RefreshError<P::Error, C, M::Error>>,
    ) -> Result<Option<SecretString>, RefreshError<P::Error, C, M::Error>> {
        let Some(target) = endpoint else {
            return Ok(None);
        };
        let Some(token) = minted? else {
            return Ok(None);
        };
        self.publish_token(&target, &token)
    }

    fn endpoint(&self) -> Result<IAMEndpoint, RefreshError<P::Error, C, M::Error>> {
        self.iam_endpoint.as_ref().map_or_else(
            || {
                self.writer_endpoint
                    .to_iam_endpoint()
                    .map_err(RefreshError::Endpoint)
            },
            |configured| Ok(configured.clone()),
        )
    }

    fn publish_token(
        &self,
        endpoint: &IAMEndpoint,
        token: &SecretString,
    ) -> Result<Option<SecretString>, RefreshError<P::Error, C, M::Error>> {
        let previous = self.url.snapshot();
        let url = assemble_refresh_url(endpoint, token, previous.as_ref())
            .map_err(|source| RefreshError::Url { source })?;
        drop(self.url.publish(Some(url.clone())));
        Ok(Some(url))
    }

    async fn safe_refresh(&self) -> Result<(), RefreshPortError<P, M, C>> {
        let target = self.attached()?;
        let _reconnection = target.hold().await;
        let prefix = target.log_prefix();
        let label = target.credential_label();
        let current = self.url.snapshot();
        let query = RefreshQuery {
            kind: self.auth_kind,
            token_url: current.as_ref().map(ExposeSecret::expose_secret),
            now: self.clock.now().naive_utc(),
        };
        let fresh =
            token_refresh_not_needed(&query).map_err(|source| RefreshError::Expiry { source })?;
        if fresh {
            tracing::debug!("{prefix}{label} still fresh; skipping redundant refresh.");
            return Ok(());
        }
        let mut restore = UrlRestore {
            slot: &self.url,
            previous: current,
            armed: true,
        };
        match self.mint_and_publish_blocking().await? {
            Some(url) => {
                target
                    .replace_held(&url)
                    .await
                    .map_err(|source| RefreshError::Replace { source })?;
                target.mark_refreshed(self.clock.now());
                tracing::info!("{prefix}{label} refreshed successfully.");
            }
            None => {
                tracing::error!("{prefix}Failed to generate new {label} during proactive refresh");
            }
        }
        restore.armed = false;
        Ok(())
    }
}

impl<P, M, C> RefreshTrigger for RefreshPort<P, M, C>
where
    P: PoolProvider + 'static,
    M: TokenMinter + 'static,
    C: Error + Send + Sync + 'static,
{
    type Error = RefreshError<P::Error, C, M::Error>;

    fn token_expired(&self) -> bool {
        let current = self.url.snapshot();
        let query = RefreshQuery {
            kind: self.auth_kind,
            token_url: current.as_ref().map(ExposeSecret::expose_secret),
            now: self.clock.now().naive_utc(),
        };
        // the port reports a bool, so an expiration outside the timestamp range counts as expired
        is_token_expired(&query).unwrap_or(true)
    }

    fn refresh(&self) -> RefreshFuture<'_, Self::Error> {
        Box::pin(self.safe_refresh())
    }

    fn minted_url(&self) -> Result<Option<SecretString>, Self::Error> {
        self.mint_and_publish()
    }
}
