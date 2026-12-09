use std::sync::{Arc, Mutex};

use axum::Router;
use betterlite_config::loader::startup::process_environment;
use betterlite_db::database_tls::options::native_connection_options;
use betterlite_db::tool_policy_store::deadline::{StatementCanceller, TlsCanceller};
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_ops::tool_policy_routes::routes::routes as mount_tool_policy;
use betterlite_server_ops::tool_policy_routes::state::{STATEMENT_DEADLINE, ToolPolicyState};
use chrono::Utc;
use secrecy::ExposeSecret as _;
use tokio_postgres::NoTls;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let canceller = statement_canceller(state);
    mount_tool_policy(ToolPolicyState {
        store: cli_writer_store(state),
        registry: Arc::new(Mutex::new(ToolPolicyRegistry::default())),
        canceller,
        deadline: STATEMENT_DEADLINE,
        now: Utc::now,
    })
}

// A timed-out statement is cancelled over the connection's own TLS mode, so the canceller carries the same connector the pool uses.
fn statement_canceller(state: &Arc<ServerState>) -> Box<dyn StatementCanceller> {
    let secrets = SecretLookup::environment_only();
    let resolved = state
        .config
        .sections
        .database_urls
        .cli_writer_url(&process_environment(), &secrets);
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

mod tests;
