use std::sync::Arc;

use crate::state::ServerState;

use super::dispatch::{ProductionDispatch, RunDispatch};
use super::generator::{GeneratorSteps, PlainSteps};
use super::hooks::{PassThroughHooks, RunHooks};

// The route's three seams: the dispatcher, the proxy hooks and the generator's serialization steps.
pub(crate) struct RunRouteState {
    // None stands for LiteLLM's llm_router is None; a server build always installs the router
    pub(crate) dispatch: Option<Arc<dyn RunDispatch>>,
    pub(crate) hooks: Arc<dyn RunHooks>,
    pub(crate) steps: Arc<dyn GeneratorSteps>,
}

impl RunRouteState {
    // llm_router is None while the config declares no deployment, and run_thread raises its HTTPException
    pub(crate) fn production(server: &Arc<ServerState>) -> Self {
        let dispatch: Option<Arc<dyn RunDispatch>> = if server.executor.deployments.is_empty() {
            None
        } else {
            Some(Arc::new(ProductionDispatch {
                server: Arc::clone(server),
            }))
        };
        Self {
            dispatch,
            hooks: Arc::new(PassThroughHooks),
            steps: Arc::new(PlainSteps),
        }
    }
}
