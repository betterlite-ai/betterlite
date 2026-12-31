use std::collections::BTreeMap;

use betterlite_config::sections::database_urls::Settings;
use betterlite_db::database_tls::options::{
    ConnectionOptionsError, NativeConnectionOptions, native_connection_options,
};
use betterlite_db::tool_policy_store::deadline::{StatementCanceller, TlsCanceller};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::{JoinError, JoinSet};
use tokio_postgres::NoTls;

// A timed-out statement is cancelled over the connection's own TLS mode, so the canceller carries the same connector the pool uses.
pub async fn statement_canceller(
    settings: &Settings,
    environment: &BTreeMap<String, String>,
    secrets: &SecretLookup,
) -> Box<dyn StatementCanceller> {
    let resolved = settings.cli_writer_url(environment, secrets).await;
    let Ok(Some(url)) = resolved else {
        return Box::new(TlsCanceller { tls: NoTls });
    };
    match connection_options(url).await {
        Ok(options) => Box::new(TlsCanceller { tls: options.tls }),
        Err(error) => {
            tracing::error!(
                %error,
                "the database TLS connector for statement cancels cannot be built"
            );
            Box::new(TlsCanceller { tls: NoTls })
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConnectorError {
    #[error(transparent)]
    Options(#[from] ConnectionOptionsError),
    #[error("database TLS task failed")]
    Task(#[from] JoinError),
    #[error("database TLS task did not start")]
    Missing,
}

// The TLS builder can load identity files and the system trust store.
pub(crate) async fn connection_options(
    url: SecretString,
) -> Result<NativeConnectionOptions, ConnectorError> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || native_connection_options(url.expose_secret()));
    tasks
        .join_next()
        .await
        .ok_or(ConnectorError::Missing)??
        .map_err(ConnectorError::from)
}
