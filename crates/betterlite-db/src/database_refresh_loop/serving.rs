use std::error::Error;
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Utc};
use futures_util::FutureExt as _;
use secrecy::SecretString;
use tokio::time::timeout as time_limit;

use crate::database_refresh::access::RefreshTrigger as _;
use crate::database_refresh::endpoint::DatabaseUrlSlot;
use crate::database_refresh::generation::{log_prefix, token_label};
use crate::database_refresh::native::{NativePool, NativePoolError, NativePoolProvider};
use crate::database_refresh::native_connect::{CONNECT_LIMIT, NativeUrlSwitch as _};
use crate::database_refresh::native_recreate::NativePoolRecreate as _;
use crate::database_refresh::replacement::ReplacementError;
use crate::database_replica::lifecycle::{ReaderRecreateError, reader_url};
use crate::database_tokens::endpoint::IAMEndpoint;
use crate::database_tokens::expiry::TokenAuthKind;

use super::lifecycle::{DatabaseRefreshLoop, RefreshLoopConfig};
use super::minting::TokenMinter;
use super::port::{RefreshError, RefreshPort, RefreshPortConfig, RefreshPortError, SharedTarget};
use super::target::{HoldFuture, RefreshTarget, TargetFuture, TargetHold};

pub type ServingLoop<M, C> = DatabaseRefreshLoop<NativePoolProvider, M, C, ServingPool>;

pub type ServingRecreateError<M, C> =
    ReaderRecreateError<RefreshPortError<NativePoolProvider, M, C>>;

// Every PostgresStore clone shares this pool, so a refresh recreates it in place instead of swapping a generation.
pub struct ServingPool {
    pub pool: Arc<NativePool>,
    pub log_prefix: String,
    pub token_auth: Option<TokenAuthKind>,
    pub last_refresh_time: Mutex<Option<DateTime<Utc>>>,
}

pub struct ServingSettings {
    pub log_prefix: String,
    pub token_auth: Option<TokenAuthKind>,
    pub url: SecretString,
    pub iam_endpoint: Option<IAMEndpoint>,
}

impl<C> RefreshTarget<NativePoolError, C> for ServingPool
where
    C: Error + Send + Sync + 'static,
{
    fn hold<'target>(&'target self) -> HoldFuture<'target> {
        Box::pin(
            self.pool
                .acquire_recreate_gate(None)
                .map(|permit| -> TargetHold<'target> { Box::new(permit) }),
        )
    }

    // the fresh URL connects before any session retires, as LiteLLM connects the replacement client before its swap
    fn replace_held<'target>(
        &'target self,
        url: &'target SecretString,
    ) -> TargetFuture<'target, NativePoolError, C> {
        Box::pin(async move {
            let current = &self.pool.connector.current;
            let previous = Arc::clone(&current.lock().unwrap_or_else(PoisonError::into_inner));
            self.pool
                .switch_url(url)
                .await
                .map_err(|source| ReplacementError::Connect { source })?;
            let recreated = time_limit(CONNECT_LIMIT, self.pool.recreate_locked(None))
                .await
                .unwrap_or_else(|_elapsed| Err(NativePoolError::Timeout));
            if let Err(source) = recreated {
                *current.lock().unwrap_or_else(PoisonError::into_inner) = previous;
                return Err(ReplacementError::Connect { source });
            }
            Ok(())
        })
    }

    fn mark_refreshed(&self, at: DateTime<Utc>) {
        *self
            .last_refresh_time
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(at);
    }

    fn log_prefix(&self) -> &str {
        self.log_prefix.as_str()
    }

    fn credential_label(&self) -> &'static str {
        token_label(self.token_auth)
    }

    fn refreshes_tokens(&self) -> bool {
        self.token_auth.is_some()
    }
}

impl<M, C> DatabaseRefreshLoop<NativePoolProvider, M, C, ServingPool>
where
    M: TokenMinter + 'static,
    C: Error + Send + Sync + 'static,
{
    #[must_use]
    pub fn serving(
        pool: Arc<NativePool>,
        settings: ServingSettings,
        config: RefreshLoopConfig<M>,
    ) -> Self {
        let url = DatabaseUrlSlot::default();
        drop(url.publish(Some(settings.url)));
        let port = Arc::new(RefreshPort::new(RefreshPortConfig {
            auth_kind: settings.token_auth,
            writer_endpoint: config.writer_endpoint,
            iam_endpoint: settings.iam_endpoint,
            url,
            clock: config.clock,
            minter: config.minter,
        }));
        let generation = Arc::new(ServingPool {
            pool,
            log_prefix: log_prefix(&settings.log_prefix),
            token_auth: settings.token_auth,
            last_refresh_time: Mutex::new(None),
        });
        let target: SharedTarget<NativePoolProvider, C> = Arc::<ServingPool>::clone(&generation);
        *port.target.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::downgrade(&target));
        Self {
            generation,
            port,
            task: Mutex::new(None),
        }
    }

    // RoutingPrismaWrapper._recreate_reader: a token pool mints a fresh URL and a password pool reopens the one it holds
    pub async fn recreate_pool(&self) -> Result<(), ServingRecreateError<M, C>> {
        let slot = &self.port.url;
        let previous = slot.snapshot();
        let serving = self.generation.as_ref();
        let minted = serving.token_auth.is_some().then(|| self.port.minted_url());
        let url = reader_url(minted, token_label(serving.token_auth), previous.as_ref())?;
        let _held = RefreshTarget::<NativePoolError, C>::hold(serving).await;
        let replaced = RefreshTarget::<NativePoolError, C>::replace_held(serving, &url).await;
        replaced.map_err(|source| {
            // the slot must name the URL the pool still serves, as safe_refresh's restore keeps it
            drop(slot.publish(previous));
            ReaderRecreateError::Recreate {
                source: RefreshError::Replace { source },
            }
        })
    }
}
