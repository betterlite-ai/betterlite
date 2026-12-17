use std::sync::Arc;

use betterlite_config::sections::database_startup::packaged;
use betterlite_config::sections::database_startup::startup::{
    StartupSettings, build_request_log_indexes, check_schema_diff, setup_database,
};
use betterlite_db::database_refresh::handle::PoolHandle as _;
use betterlite_db::database_refresh::native::NativePool;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::DatabaseFailure;
use betterlite_db::migration_deploy::catalog::Migration;
use betterlite_db::migration_drift::comparison::SchemaCheck;
use betterlite_db::migration_ledger::lock::{JitterSource, LockError, SystemJitter};
use betterlite_db::migration_recovery::RecoveryError;
use secrecy::SecretString;

use super::credentials::MintedCredentials;
use super::heartbeat::HeartbeatTask;
use super::reader::{PoolPlan, ReaderPool, open_pools};
use super::refresh::{CredentialRefresh, PoolCredentials};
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

pub struct PoolInputs {
    pub credentials: Option<Arc<dyn PoolCredentials>>,
    pub reader_url: Option<SecretString>,
    pub availability: Arc<Availability>,
}

pub struct NativeDatabase<Startup = NativeStartup> {
    reader_connected: bool,
    startup: Arc<Startup>,
    settings: Arc<StartupSettings>,
    state: DatabaseState,
    pools: PoolPlan,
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
    pub fn packaged(settings: StartupSettings, inputs: PoolInputs) -> Result<Self, LockError> {
        Ok(Self::with_startup(
            Arc::new(NativeStartup::packaged(settings.clone())?),
            settings,
            inputs,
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
        inputs: PoolInputs,
    ) -> Self {
        // proxy_server builds prisma_client only from DATABASE_URL, so DIRECT_URL alone is no database
        let state = DatabaseState {
            configured: settings.database_url.is_some(),
        };
        let credentials = inputs
            .credentials
            .unwrap_or_else(|| Arc::new(MintedCredentials::without_tokens()));
        Self {
            reader_connected: false,
            startup,
            settings: Arc::new(settings),
            state,
            pools: PoolPlan {
                credentials,
                reader_url: inputs.reader_url,
                availability: inputs.availability,
            },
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
                reader: None,
            });
        };
        let opened = match open_pools(&self.pools, url, self.reader_connected).await {
            Ok(opened) => opened,
            Err(error) => {
                startup.shutdown().await;
                return Err(error);
            }
        };
        Ok(Running {
            state: self.state,
            startup: Some(startup),
            heartbeat: Some(opened.heartbeat),
            refresh: Some(opened.refresh),
            pool: Some(opened.writer),
            reader: opened.reader,
        })
    }

    #[must_use]
    pub const fn with_reader_status(mut self, connected: bool) -> Self {
        self.reader_connected = connected;
        self
    }
}

// What a finished startup owns. B4448 reads the state; shutdown deregisters, drains and closes.
pub struct Running {
    pub state: DatabaseState,
    pub startup: Option<Startup>,
    pub heartbeat: Option<HeartbeatTask>,
    pub refresh: Option<Arc<dyn CredentialRefresh>>,
    pub pool: Option<Arc<NativePool>>,
    pub reader: Option<ReaderPool>,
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

    // RoutingPrismaWrapper stops the writer's refresh task, then the reader's
    pub async fn stop_refresh(&mut self) {
        let writer = self.refresh.take().map(|refresh| (refresh, "database"));
        let reader = self
            .reader
            .as_ref()
            .map(|reader| (Arc::clone(&reader.refresh), "read replica"));
        for (refresh, pool) in writer.into_iter().chain(reader) {
            if let Err(error) = refresh.stop().await {
                tracing::error!(
                    "the {pool} credential refresh task stopped with an error: {error}"
                );
            }
        }
    }

    pub async fn close(&mut self) {
        if let Some(startup) = self.startup.take() {
            startup.shutdown().await;
        }
        if let Some(pool) = self.pool.take() {
            pool.close();
        }
        if let Some(reader) = self.reader.take() {
            reader.pool.close();
        }
    }

    // LiteLLM's shutdown order: deregister this worker, drain owned work, then close the pool
    pub async fn shutdown(mut self) {
        self.stop_heartbeat().await;
        self.stop_refresh().await;
        self.close().await;
    }
}
