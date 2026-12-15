use std::sync::Arc;

use betterlite_config::sections::database_startup::packaged;
use betterlite_config::sections::database_startup::startup::{
    StartupSettings, build_request_log_indexes, check_schema_diff, setup_database,
};
use betterlite_db::database_refresh::handle::{PoolHandle as _, PoolProvider as _};
use betterlite_db::database_refresh::native::{NativePool, NativePoolProvider};
use betterlite_db::db_lifecycle::DatabaseFailure;
use betterlite_db::migration_deploy::catalog::Migration;
use betterlite_db::migration_drift::comparison::SchemaCheck;
use betterlite_db::migration_ledger::lock::{JitterSource, LockError, SystemJitter};
use betterlite_db::migration_recovery::RecoveryError;
use betterlite_db::worker_heartbeat::{
    PostgresDatabase, ProxyWorkerHeartbeat, SystemWorkerIdentity,
};
use secrecy::SecretString;

use super::heartbeat::HeartbeatTask;
use super::refresh::CredentialRefresh;
use super::serving::{ServingStartup, Startup, StartupDatabase, StartupError, StartupFuture};
use super::state::DatabaseState;

// The startup policy's database work over the packaged migrations and the native pools.
pub struct NativeStartup {
    settings: StartupSettings,
    catalog: Vec<Migration>,
    schema_prisma: &'static [u8],
    jitter: Box<dyn JitterSource>,
}

impl NativeStartup {
    pub fn packaged(settings: StartupSettings) -> Result<Self, LockError> {
        Ok(Self {
            settings,
            catalog: packaged::migrations(),
            schema_prisma: packaged::SCHEMA_PRISMA,
            jitter: Box::new(SystemJitter::try_new()?),
        })
    }
}

impl StartupDatabase for NativeStartup {
    fn check(&self) -> StartupFuture<'_, SchemaCheck> {
        Box::pin(check_schema_diff(&self.settings))
    }

    fn migrate(&self) -> StartupFuture<'_, Result<(), RecoveryError>> {
        Box::pin(setup_database(
            &self.settings,
            &self.catalog,
            self.schema_prisma,
            self.jitter.as_ref(),
        ))
    }

    fn build_indexes(&self) -> StartupFuture<'_, bool> {
        Box::pin(build_request_log_indexes(&self.settings))
    }
}

pub struct NativeDatabase<Startup = NativeStartup> {
    reader_connected: bool,
    startup: Arc<Startup>,
    settings: Arc<StartupSettings>,
    state: DatabaseState,
    refresh: Option<Arc<dyn CredentialRefresh>>,
}

impl DatabaseFailure for StartupError {
    fn is_connection_failure(&self) -> bool {
        match self {
            Self::Pool { source } => source.is_connection_failure(),
            Self::Unrecoverable { .. } | Self::SetupFailed | Self::Heartbeat { .. } => false,
        }
    }
}

impl NativeDatabase<NativeStartup> {
    pub fn packaged(
        settings: StartupSettings,
        refresh: Option<Arc<dyn CredentialRefresh>>,
    ) -> Result<Self, LockError> {
        Ok(Self::with_startup(
            Arc::new(NativeStartup::packaged(settings.clone())?),
            settings,
            refresh,
        ))
    }
}

impl<Startup> NativeDatabase<Startup>
where
    Startup: StartupDatabase + 'static,
{
    #[must_use]
    pub fn with_startup(
        startup: Arc<Startup>,
        settings: StartupSettings,
        refresh: Option<Arc<dyn CredentialRefresh>>,
    ) -> Self {
        // proxy_server builds prisma_client only from DATABASE_URL, so DIRECT_URL alone is no database
        let state = DatabaseState {
            configured: settings.database_url.is_some(),
        };
        Self {
            reader_connected: false,
            startup,
            settings: Arc::new(settings),
            state,
            refresh,
        }
    }

    pub async fn start(&self) -> Result<Running, StartupError> {
        let database: Arc<dyn StartupDatabase> = Arc::<Startup>::clone(&self.startup);
        let serving = ServingStartup {
            database,
            settings: Arc::clone(&self.settings),
            state: self.state,
        };
        let startup = serving.start().await?;
        let Some(url) = self.settings.database_url.as_ref() else {
            return Ok(Running {
                state: self.state,
                startup: Some(startup),
                heartbeat: None,
                refresh: None,
                pool: None,
            });
        };
        let (pool, heartbeat) = match open_pool(url, self.reader_connected).await {
            Ok(opened) => opened,
            Err(error) => {
                startup.shutdown().await;
                return Err(error);
            }
        };
        if let Some(refresh) = &self.refresh {
            refresh.start();
        }
        Ok(Running {
            state: self.state,
            startup: Some(startup),
            heartbeat,
            refresh: self.refresh.clone(),
            pool: Some(pool),
        })
    }

    #[must_use]
    pub const fn with_reader_status(mut self, connected: bool) -> Self {
        self.reader_connected = connected;
        self
    }
}

// A reader-only start keeps the writer pool for recovery without registering a heartbeat.
async fn open_pool(
    url: &SecretString,
    reader_connected: bool,
) -> Result<(Arc<NativePool>, Option<HeartbeatTask>), StartupError> {
    let pool = match NativePoolProvider.build(url, None) {
        Ok(pool) => Arc::new(pool),
        Err(source) => return Err(StartupError::Pool { source }),
    };
    let client = match pool.session().await {
        Ok(client) => client,
        Err(source) if reader_connected && source.is_connection_failure() => {
            tracing::warn!("Writer unavailable, serving reads from the read replica: {source}");
            return Ok((pool, None));
        }
        Err(source) => {
            pool.close();
            return Err(StartupError::Pool { source });
        }
    };
    let heartbeat = match ProxyWorkerHeartbeat::new(None, &SystemWorkerIdentity) {
        Ok(heartbeat) => heartbeat,
        Err(source) => {
            pool.close();
            return Err(StartupError::Heartbeat { source });
        }
    };
    let task =
        HeartbeatTask::start(Arc::new(heartbeat), Arc::new(PostgresDatabase { client })).await;
    Ok((pool, Some(task)))
}

// What a finished startup owns. B4448 reads the state; shutdown deregisters, drains and closes.
pub struct Running {
    pub state: DatabaseState,
    pub startup: Option<Startup>,
    pub heartbeat: Option<HeartbeatTask>,
    pub refresh: Option<Arc<dyn CredentialRefresh>>,
    pub pool: Option<Arc<NativePool>>,
}

impl Running {
    pub async fn stop_heartbeat(&mut self) {
        if let Some(heartbeat) = self.heartbeat.take()
            && let Err(error) = heartbeat.stop().await
            && error.is_panic()
        {
            tracing::error!("the proxy worker heartbeat task stopped with an error: {error}");
        }
    }

    pub async fn stop_refresh(&mut self) {
        if let Some(refresh) = self.refresh.take()
            && let Err(error) = refresh.stop().await
        {
            tracing::error!("the database credential refresh task stopped with an error: {error}");
        }
    }

    pub async fn close(&mut self) {
        if let Some(startup) = self.startup.take() {
            startup.shutdown().await;
        }
        if let Some(pool) = self.pool.take() {
            pool.close();
        }
    }

    // LiteLLM's shutdown order: deregister this worker, drain owned work, then close the pool
    pub async fn shutdown(mut self) {
        self.stop_heartbeat().await;
        self.stop_refresh().await;
        self.close().await;
    }
}
