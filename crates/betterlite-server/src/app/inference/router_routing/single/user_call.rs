use std::sync::Arc;

use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_completion::types::AttemptScope;

use super::{Outcome, Single};
use crate::app::inference::router_routing::failure::generic_failure;
use crate::app::inference::user_router::UserRouter;
use crate::state::ServerState;

// Router.atext_completion or Router.aembedding on a per-request router's own single calls and executor
pub(crate) async fn user_single(
    state: &Arc<ServerState>,
    user: &UserRouter,
    route: &'static str,
    data: JsonMap,
    scope: AttemptScope,
) -> Outcome {
    let calls = &user.calls;
    let executor = calls
        .call_types
        .executors
        .executor(route)
        .map_err(generic_failure)?;
    let single = Single {
        calls: Arc::clone(&calls.single),
        router: Arc::clone(&user.router),
        state: Arc::clone(state),
        executor,
        route,
        scope,
    };
    single.routed(data, false).await
}
