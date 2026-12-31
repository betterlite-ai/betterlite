use std::sync::{Arc, Mutex};

use axum::Router;
use betterlite_config::loader::startup::process_environment;
use betterlite_db::tool_policy_store::deadline::{CancellationFuture, StatementCanceller};
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_server_ops::tool_policy_routes::routes::routes as mount_tool_policy;
use betterlite_server_ops::tool_policy_routes::state::{STATEMENT_DEADLINE, ToolPolicyState};
use chrono::Utc;
use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared};
use tokio_postgres::CancelToken;

use crate::spend::runtime::canceller::statement_canceller;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

// Route assembly is synchronous. Share the connector once the first cancellation needs it.
struct DeferredCanceller(Shared<BoxFuture<'static, Arc<dyn StatementCanceller>>>);

impl StatementCanceller for DeferredCanceller {
    fn cancel<'token>(&self, token: &'token CancelToken) -> CancellationFuture<'token> {
        let ready = self.0.clone();
        Box::pin(async move { ready.await.cancel(token).await })
    }
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let environment = process_environment();
    let settings = state.config.sections.database_urls.clone();
    let secrets = Arc::clone(&state.shared.secrets);
    let resolve = async move {
        let canceller = statement_canceller(&settings, &environment, &secrets).await;
        Arc::<dyn StatementCanceller>::from(canceller)
    };
    mount_tool_policy(ToolPolicyState {
        store: routed_stores(state),
        reconnect: state.shared.db_reconnect.as_ref().map(Arc::clone),
        registry: Arc::new(Mutex::new(ToolPolicyRegistry::default())),
        canceller: Box::new(DeferredCanceller(resolve.boxed().shared())),
        deadline: STATEMENT_DEADLINE,
        now: Utc::now,
    })
}

mod tests;
