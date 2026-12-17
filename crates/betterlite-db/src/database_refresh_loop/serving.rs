use std::error::Error;
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Utc};
use futures_util::FutureExt as _;
use futures_util::future::OptionFuture;
use secrecy::SecretString;
use tokio::task::JoinSet;
use tokio::time::timeout as time_limit;

use crate::database_refresh::access::{RefreshTrigger as _, refresh_if_expired};
use crate::database_refresh::endpoint::DatabaseUrlSlot;
use crate::database_refresh::generation::{log_prefix, token_label};
use crate::database_refresh::native::{NativePool, NativePoolError, NativePoolProvider};
use crate::database_refresh::native_connect::{CONNECT_LIMIT, NativeUrlSwitch as _, RefreshCheck};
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

// refreshes a session opened with an expired token schedules; the pool owns them, so dropping it aborts them
pub type AccessTasks = Mutex<JoinSet<()>>;

// Every PostgresStore clone shares this pool, so a refresh recreates it in place instead of swapping a generation.
pub struct ServingPool {
    pub pool: Arc<NativePool>,
    pub log_prefix: String,
    pub token_auth: Option<TokenAuthKind>,
    pub last_refresh_time: Mutex<Option<DateTime<Utc>>>,
    pub access_tasks: Arc<AccessTasks>,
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

// a session opened while the token is expired schedules one background refresh and connects with the current options
fn expiry_check<M, C>(
    port: &Arc<RefreshPort<NativePoolProvider, M, C>>,
    tasks: &Arc<AccessTasks>,
    prefix: String,
    label: &'static str,
) -> RefreshCheck
where
    M: TokenMinter + 'static,
    C: Error + Send + Sync + 'static,
{
    let weak_port = Arc::downgrade(port);
    let weak_tasks = Arc::downgrade(tasks);
    Arc::new(move || {
        let (Some(live_port), Some(live_tasks)) = (weak_port.upgrade(), weak_tasks.upgrade())
        else {
            return;
        };
        let _expired = refresh_if_expired(live_port.as_ref(), || {
            spawn_refresh(&live_port, &live_tasks, &prefix, label);
        });
    })
}

fn spawn_refresh<M, C>(
    port: &Arc<RefreshPort<NativePoolProvider, M, C>>,
    tasks: &AccessTasks,
    prefix: &str,
    label: &'static str,
) where
    M: TokenMinter + 'static,
    C: Error + Send + Sync + 'static,
{
    tracing::warn!(
        "{prefix}{label} expired during database access - proactive refresh may have failed. Scheduling async refresh; the current request may fail and be retried with the fresh token."
    );
    let refresh = Arc::clone(port);
    let task_prefix = prefix.to_owned();
    let mut owned = tasks.lock().unwrap_or_else(PoisonError::into_inner);
    while let Some(finished) = owned.try_join_next() {
        if let Err(error) = finished {
            tracing::error!("{prefix}Background {label} refresh task ended abnormally: {error}");
        }
    }
    owned.spawn(async move {
        if let Err(error) = refresh.refresh().await {
            tracing::error!("{task_prefix}Background {label} refresh failed: {error}");
        }
    });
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
        let access_tasks = Arc::new(AccessTasks::default());
        let prefix = log_prefix(&settings.log_prefix);
        if settings.token_auth.is_some() {
            pool.install_refresh_check(expiry_check(
                &port,
                &access_tasks,
                prefix.clone(),
                token_label(settings.token_auth),
            ));
        }
        let generation = Arc::new(ServingPool {
            pool,
            log_prefix: prefix,
            token_auth: settings.token_auth,
            last_refresh_time: Mutex::new(None),
            access_tasks,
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
        let minted = OptionFuture::from(
            serving
                .token_auth
                .map(|_| self.port.mint_and_publish_blocking()),
        )
        .await;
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
