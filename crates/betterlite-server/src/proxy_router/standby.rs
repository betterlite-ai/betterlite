use std::sync::Arc;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_router_ports::proxy_router::error::ProxyRouterError;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared};
use tokio_util::task::TaskTracker;

use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::router::ProxyRouter;
use crate::state::ServerState;

mod tests;

// load_config's Router over the same config, built away from the async threads since the build parses the catalog
pub(crate) fn config_router(server: &ServerState) -> Result<Arc<ProxyRouter>, ProxyRouterError> {
    let construction = RouterConstruction::from_snapshot(
        server.shared.environment.clone(),
        server
            .config
            .sections
            .deployment_construction
            .ptu_cost_attribution,
    );
    ProxyRouter::build(RouterParts::from_config(
        &server.config,
        false,
        construction,
    ))
    .map(Arc::new)
}

pub(crate) type StandbyRouter = Shared<BoxFuture<'static, Option<Arc<ProxyRouter>>>>;

// Nothing starts until the first read awaits it, and every clone reads the one answer.
pub(crate) fn standby_router<Build>(tasks: &TaskTracker, build: Build) -> StandbyRouter
where
    Build: FnOnce() -> Option<Arc<ProxyRouter>> + Send + 'static,
{
    let tracker = tasks.clone();
    async move {
        match tracker.spawn_blocking(build).await {
            Ok(router) => router,
            Err(error) => {
                tracing::error!(%error, "the standby router build stopped");
                None
            }
        }
    }
    .boxed()
    .shared()
}

// The router a route serves from: the installed handle first, else one config stand-in shared by its readers.
pub(crate) struct ServingRouter {
    pub(crate) installed: Arc<RouterHandle>,
    pub(crate) standby: StandbyRouter,
}

impl ServingRouter {
    pub(crate) fn configured(state: &Arc<ServerState>, failed: fn(&ProxyRouterError)) -> Self {
        let server = Arc::clone(state);
        let standby = standby_router(&state.shared.client.tracker, move || {
            config_router(&server).inspect_err(failed).ok()
        });
        Self {
            installed: Arc::clone(&state.shared.router),
            standby,
        }
    }

    pub(crate) async fn current(&self) -> Option<Arc<ProxyRouter>> {
        match self.installed.get() {
            Some(router) => Some(router),
            None => self.standby.clone().await,
        }
    }
}
