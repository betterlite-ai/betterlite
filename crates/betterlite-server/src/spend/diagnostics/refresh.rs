use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::database_urls::Settings as DatabaseUrlSettings;
use betterlite_db::database_tls::options::{ConnectionOptionsError, native_connection_options};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::timeout;

// LiteLLM opens the refresh client with http_client={"timeout": 6000}
pub const REFRESH_TIMEOUT: Duration = Duration::from_mins(100);

const REFRESH_SQL: &str = r#"REFRESH MATERIALIZED VIEW "MonthlyGlobalSpend""#;

#[derive(Debug, thiserror::Error)]
pub enum RefreshError {
    #[error("the refresh database URL could not be resolved")]
    Unavailable,
    #[error("the refresh database URL has no usable connection options: {source}")]
    ConnectionOptions {
        #[source]
        source: ConnectionOptionsError,
    },
    #[error("the refresh connection pool could not be built: {source}")]
    Pool {
        #[source]
        source: deadpool_postgres::BuildError,
    },
    #[error("could not open the refresh database connection: {source}")]
    Open {
        #[source]
        source: deadpool_postgres::PoolError,
    },
    #[error("the materialized view refresh failed: {source}")]
    Query {
        #[source]
        source: tokio_postgres::Error,
    },
    #[error("timed out refreshing the monthly global spend view")]
    Timeout,
}

#[async_trait]
pub trait MaterializedViewRefresh: Send + Sync {
    async fn refresh_monthly_global_spend(&self) -> Result<(), RefreshError>;
}

pub struct PostgresViewRefresh {
    url: SecretString,
}

impl PostgresViewRefresh {
    // the refresh connection resolves the same URL the CLI wrote; a missing or unresolvable one leaves no refresh
    pub async fn from_settings(
        settings: &DatabaseUrlSettings,
        environment: &BTreeMap<String, String>,
        secrets: &SecretLookup,
    ) -> Option<Self> {
        match settings.cli_writer_url(environment, secrets).await {
            Ok(Some(url)) => Some(Self { url }),
            Ok(None) => None,
            Err(error) => {
                tracing::error!(error = %error, "the refresh database URL cannot be resolved");
                None
            }
        }
    }

    // the connection is a pool of one that closes when the refresh ends, as LiteLLM opens a client per call
    async fn open_and_refresh(&self) -> Result<(), RefreshError> {
        let options = native_connection_options(self.url.expose_secret())
            .map_err(|source| RefreshError::ConnectionOptions { source })?;
        let pool = Pool::builder(Manager::new(options.config, options.tls))
            .max_size(1)
            .build()
            .map_err(|source| RefreshError::Pool { source })?;
        let client = pool
            .get()
            .await
            .map_err(|source| RefreshError::Open { source })?;
        client
            .batch_execute(REFRESH_SQL)
            .await
            .map_err(|source| RefreshError::Query { source })?;
        drop(client);
        pool.close();
        Ok(())
    }
}

#[async_trait]
impl MaterializedViewRefresh for PostgresViewRefresh {
    async fn refresh_monthly_global_spend(&self) -> Result<(), RefreshError> {
        match timeout(REFRESH_TIMEOUT, self.open_and_refresh()).await {
            Err(_elapsed) => Err(RefreshError::Timeout),
            Ok(result) => result,
        }
    }
}
