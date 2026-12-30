pub mod judges;

mod leg_logging;
mod router_call;
mod router_shadow;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router_ports::router_source::{NoRouter, RouterSource};
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_server_inference::judge_targets::router::JudgeRouter;
use betterlite_server_inference::shadow_calls::{ShadowRouter, ShadowRouterProvider};
use betterlite_server_inference::shadow_eval_logger::traits::ShadowRouterAliases;
use thiserror::Error;

use self::judges::RouterJudge;
use self::leg_logging::LegLogging;
use self::router_shadow::RouterShadow;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_completion::{RouterPortError, router_completion};
use crate::app::inference::success_logging::SuccessExit;
use crate::server::ServerError;
use crate::state::ServerState;

#[derive(Debug, Error)]
pub enum ShadowRoutersError {
    #[error(transparent)]
    Completion(#[from] RouterPortError),
    #[error("the judge's response metadata could not be built: {0}")]
    Metadata(#[source] Box<RouterCallsError>),
    #[error("the logging wiring did not start: {0}")]
    Wiring(#[source] Box<ServerError>),
    #[error("the redaction patterns did not compile: {0}")]
    Redaction(#[source] RedactionError),
}

// LiteLLM's default_router_provider reads llm_router per call, so every method asks the source once and keeps that answer
pub struct ShadowRouters {
    pub(crate) source: Arc<dyn RouterSource>,
    pub(crate) completion: RouterCompletion,
    pub(crate) logging: Arc<LegLogging>,
}

fn build_logging(state: &Arc<ServerState>) -> Result<Arc<LegLogging>, ShadowRoutersError> {
    let logging = LegLogging {
        success: SuccessExit::for_server(state)
            .map_err(|error| ShadowRoutersError::Wiring(Box::new(error)))?,
        failure: FailureExit::for_server(state)
            .map_err(|error| ShadowRoutersError::Wiring(Box::new(ServerError::from(error))))?,
        loggers: state.callback_loggers.resolver(),
        redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
            .map_err(ShadowRoutersError::Redaction)?,
    };
    Ok(Arc::new(logging))
}

pub fn shadow_routers(state: &Arc<ServerState>) -> Result<ShadowRouters, ShadowRoutersError> {
    let completion = router_completion(state)?.completion;
    let handle = Arc::clone(&state.shared.router);
    Ok(ShadowRouters {
        source: handle,
        completion,
        logging: build_logging(state)?,
    })
}

impl ShadowRouterProvider for ShadowRouters {
    // RouterCompletion reads the router again on every call, so the shadow arm only needs one installed now
    fn shadow_router(&self) -> Option<Arc<dyn ShadowRouter>> {
        self.source.current().ok()?;
        Some(Arc::new(RouterShadow {
            completion: self.completion.clone(),
            logging: Arc::clone(&self.logging),
        }))
    }

    fn judge_router(&self) -> Option<Arc<dyn JudgeRouter>> {
        let router = self.source.current().ok()?;
        Some(Arc::new(RouterJudge {
            router,
            completion: self.completion.clone(),
            logging: Arc::clone(&self.logging),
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
