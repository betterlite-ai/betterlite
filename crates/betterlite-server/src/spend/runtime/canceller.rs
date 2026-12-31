use std::collections::BTreeMap;

use betterlite_config::types::Config;
use betterlite_db::database_tls::options::native_connection_options;
use betterlite_db::tool_policy_store::deadline::{StatementCanceller, TlsCanceller};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::ExposeSecret as _;
use tokio_postgres::NoTls;

// A timed-out statement is cancelled over the connection's own TLS mode, so the canceller carries the same connector the pool uses.
pub async fn statement_canceller(
    config: &Config,
    environment: &BTreeMap<String, String>,
    secrets: &SecretLookup,
) -> Box<dyn StatementCanceller> {
    let resolved = config
        .sections
        .database_urls
        .cli_writer_url(environment, secrets)
        .await;
    let Ok(Some(url)) = resolved else {
        return Box::new(TlsCanceller { tls: NoTls });
    };
    match native_connection_options(url.expose_secret()) {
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
