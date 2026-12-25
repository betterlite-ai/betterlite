pub mod judges;

mod router_call;
mod router_shadow;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_router_ports::router_source::{NoRouter, RouterSource};
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_server_inference::judge_targets::router::JudgeRouter;
use betterlite_server_inference::shadow_calls::{ShadowRouter, ShadowRouterProvider};
use betterlite_server_inference::shadow_eval_logger::traits::ShadowRouterAliases;

use self::judges::RouterJudge;
use self::router_shadow::RouterShadow;
use crate::app::inference::router_completion::{RouterPortError, router_completion};
use crate::state::ServerState;

// LiteLLM's default_router_provider reads llm_router per call, so every method asks the source once and keeps that answer
pub struct ShadowRouters {
    pub source: Arc<dyn RouterSource>,
    pub completion: RouterCompletion,
}

pub fn shadow_routers(state: &Arc<ServerState>) -> Result<ShadowRouters, RouterPortError> {
    let completion = router_completion(state)?.completion;
    let handle = Arc::clone(&state.shared.router);
    Ok(ShadowRouters {
        source: handle,
        completion,
    })
}

impl ShadowRouterProvider for ShadowRouters {
    // RouterCompletion reads the router again on every call, so the shadow arm only needs one installed now
    fn shadow_router(&self) -> Option<Arc<dyn ShadowRouter>> {
        self.source.current().ok()?;
        Some(Arc::new(RouterShadow {
            completion: self.completion.clone(),
        }))
    }

    fn judge_router(&self) -> Option<Arc<dyn JudgeRouter>> {
        let router = self.source.current().ok()?;
        Some(Arc::new(RouterJudge {
            router,
            completion: self.completion.clone(),
        }))
    }
}

impl ShadowRouterAliases for ShadowRouters {
    fn model_group_aliases(&self) -> BTreeMap<String, String> {
        match self.source.current() {
            Ok(router) => router.model_group_aliases().into_iter().collect(),
            Err(NoRouter) => BTreeMap::new(),
        }
    }
}
