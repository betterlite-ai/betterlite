use std::sync::Arc;

use betterlite_db::database_refresh::handle::{PoolHandle as _, PoolProvider as _};
use betterlite_db::database_refresh::native::{NativePool, NativePoolError, NativePoolProvider};
use betterlite_db::database_refresh::native_connect::CONNECT_LIMIT;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::lifecycle::connect_outcome;
use betterlite_db::db_lifecycle::replica_fallback::initialize_reader;
use betterlite_db::worker_heartbeat::{ProxyWorkerHeartbeat, SystemWorkerIdentity};
use secrecy::SecretString;
use tokio::task::JoinSet;

use super::heartbeat::HeartbeatTask;
use super::refresh::{
    CredentialError, CredentialRefresh, PoolCredentials, PoolSide, ReaderOpening,
};
use super::serving::StartupError;

// The read replica pool and its credential refresh, as B10359's reader recreate and B10360's read routing take them.
pub struct ReaderPool {
    pub pool: Arc<NativePool>,
    pub refresh: Arc<dyn CredentialRefresh>,
}

pub struct NativePools {
    pub writer: Arc<NativePool>,
    pub reader: Option<ReaderPool>,
}

pub(super) struct PoolPlan {
    pub(super) credentials: Arc<dyn PoolCredentials>,
    pub(super) reader_url: Option<SecretString>,
    pub(super) availability: Arc<Availability>,
}

pub(super) struct OpenedPools {
    pub(super) pools: NativePools,
    pub(super) heartbeat: HeartbeatTask,
    pub(super) refresh: Arc<dyn CredentialRefresh>,
}

#[derive(Debug, thiserror::Error)]
#[error("the reader opening task returned no result")]
struct ReaderTaskMissing;

struct OpenedReader {
    pool: Arc<NativePool>,
    opening: ReaderOpening,
}

// the reader is opt-in, so one that cannot be built leaves the deployment writer-only until a restart
async fn open_reader(
    credentials: Arc<dyn PoolCredentials>,
    configured: SecretString,
) -> Option<OpenedReader> {
    let mut openings = JoinSet::new();
    openings.spawn_blocking(move || {
        credentials.reader_url(&configured).and_then(|opening| {
            NativePoolProvider
                .build(&opening.url, None)
                .map(|pool| OpenedReader {
                    pool: Arc::new(pool),
                    opening,
                })
                .map_err(|error| CredentialError {
                    source: Arc::new(error),
                })
        })
    });
    let opened = match openings.join_next().await {
        Some(Ok(result)) => result,
        Some(Err(source)) => Err(CredentialError {
            source: Arc::new(source),
        }),
        None => Err(CredentialError {
            source: Arc::new(ReaderTaskMissing),
        }),
    };
    let label = opened
        .as_ref()
        .ok()
        .and_then(|reader| reader.opening.token_label);
    initialize_reader(Some(opened), label)
}

async fn first_sessions(
    availability: &Availability,
    writer: &NativePool,
    reader: Option<&NativePool>,
    reader_connected: bool,
) -> Result<(), NativePoolError> {
    let writer_error = writer.connect(Some(CONNECT_LIMIT)).await.err();
    match (reader, writer_error) {
        (Some(pool), writer_failure) => {
            let reader_error = pool.connect(Some(CONNECT_LIMIT)).await.err();
            connect_outcome(availability, writer_failure, reader_error)
        }
        (None, None) => Ok(()),
        (None, Some(error)) if reader_connected => connect_outcome(availability, Some(error), None),
        (None, Some(error)) => Err(error),
    }
}

pub(super) async fn open_pools(
    plan: &PoolPlan,
    url: &SecretString,
    reader_connected: bool,
) -> Result<OpenedPools, StartupError> {
    let writer = NativePoolProvider
        .build(url, None)
        .map(Arc::new)
        .map_err(|source| StartupError::Pool { source })?;
    let reader = match plan.reader_url.as_ref() {
        Some(configured) => open_reader(Arc::clone(&plan.credentials), configured.clone()).await,
        None => None,
    };
    let reader_pool = reader.as_ref().map(|opened| opened.pool.as_ref());
    let connected = first_sessions(&plan.availability, &writer, reader_pool, reader_connected)
        .await
        .map_err(|source| StartupError::Pool { source });
    let identity = connected.and_then(|()| {
        ProxyWorkerHeartbeat::new(None, &SystemWorkerIdentity)
            .map_err(|source| StartupError::Heartbeat { source })
    });
    let beating = match identity {
        Ok(beats) => beats,
        Err(error) => {
            writer.close();
            if let Some(opened) = &reader {
                opened.pool.close();
            }
            return Err(error);
        }
    };
    let heartbeat = HeartbeatTask::start(Arc::new(beating), Arc::clone(&writer)).await;
    Ok(start_refreshes(plan, url, writer, heartbeat, reader))
}

// PrismaClient tags the writer "[writer]" only when DATABASE_URL_READ_REPLICA is set, and both refreshes start writer first
fn start_refreshes(
    plan: &PoolPlan,
    url: &SecretString,
    writer: Arc<NativePool>,
    heartbeat: HeartbeatTask,
    reader: Option<OpenedReader>,
) -> OpenedPools {
    let log_prefix = if plan.reader_url.is_some() {
        "[writer]"
    } else {
        ""
    };
    let writer_side = PoolSide::Writer { log_prefix };
    let refresh = plan
        .credentials
        .refresh(Arc::clone(&writer), url.clone(), writer_side);
    let replica = reader.map(|opened| {
        let reader_side = PoolSide::Reader {
            iam_endpoint: opened.opening.iam_endpoint,
        };
        ReaderPool {
            refresh: plan.credentials.refresh(
                Arc::clone(&opened.pool),
                opened.opening.url,
                reader_side,
            ),
            pool: opened.pool,
        }
    });
    refresh.start();
    if let Some(started) = &replica {
        started.refresh.start();
    }
    OpenedPools {
        pools: NativePools {
            writer,
            reader: replica,
        },
        heartbeat,
        refresh,
    }
}
