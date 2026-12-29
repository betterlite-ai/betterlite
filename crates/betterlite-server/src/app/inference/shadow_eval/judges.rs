use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::CallTimes;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_completion::{RouterCompletion, RouterCompletionParts};
use betterlite_server_inference::judge_targets::call::JudgeCall;
use betterlite_server_inference::judge_targets::error::JudgeDispatchError;
use betterlite_server_inference::judge_targets::router::JudgeRouter;
use betterlite_server_inference::judge_targets::sdk::JudgeSdk;

use super::leg_logging::LegLogging;
use super::router_call::routed_body;
use super::{ShadowRoutersError, shadow_routers};
use crate::state::ServerState;

const ROUTER_STREAM: &str = "the judge router call answered a stream";
const SDK_STREAM: &str = "the judge SDK call answered a stream";

// the router judge keeps the router it was resolved from, so one judge call never mixes two routers
pub struct RouterJudge {
    pub(crate) router: Arc<ProxyRouter>,
    pub(crate) completion: RouterCompletion,
    pub(crate) logging: Arc<LegLogging>,
}

// litellm.acompletion for a public model name no deployment serves
pub struct SdkJudge {
    // Calling the shared ChatTarget directly skips deployment selection but keeps its clients and pricing.
    parts: Arc<RouterCompletionParts>,
    logging: Arc<LegLogging>,
}

enum JudgeArm<'arm> {
    Router(&'arm RouterJudge),
    Sdk(&'arm SdkJudge),
}

pub fn judge_sdk(state: &Arc<ServerState>) -> Result<SdkJudge, ShadowRoutersError> {
    let routers = shadow_routers(state)?;
    Ok(SdkJudge {
        parts: routers.completion.parts,
        logging: routers.logging,
    })
}

async fn judge_dispatch(arm: JudgeArm<'_>, call: JudgeCall) -> Result<Json, JudgeDispatchError> {
    let mut arguments = call.arguments().map_err(|error| JudgeDispatchError {
        message: error.to_string(),
    })?;
    let message = match arm {
        JudgeArm::Router(judge) => {
            match routed_body(&judge.completion, &judge.logging, arguments, ROUTER_STREAM).await {
                Ok(body) => return Ok(body),
                Err(error) => error.to_string(),
            }
        }
        JudgeArm::Sdk(judge) => match judge.logging.start(&mut arguments) {
            Ok(handle) => return judge.dispatch(&handle, &arguments).await,
            Err(error) => error.to_string(),
        },
    };
    Err(JudgeDispatchError { message })
}

#[async_trait]
impl JudgeRouter for RouterJudge {
    fn resolved_litellm_models(&self, model: &str, team_id: Option<&str>) -> Vec<String> {
        let snapshot = self.router.catalog_snapshot();
        let indexes = self.router.indexes_snapshot();
        let queries = self.router.catalog_queries(&snapshot, &indexes);
        match queries.resolved_litellm_models(model, team_id) {
            Ok(models) => models,
            Err(error) => {
                tracing::debug!(%error, model, "the judge model's router lookup failed");
                Vec::new()
            }
        }
    }

    async fn acompletion(&self, call: JudgeCall) -> Result<Json, JudgeDispatchError> {
        judge_dispatch(JudgeArm::Router(self), call).await
    }
}

#[async_trait]
impl JudgeSdk for SdkJudge {
    async fn acompletion(&self, call: JudgeCall) -> Result<Json, JudgeDispatchError> {
        judge_dispatch(JudgeArm::Sdk(self), call).await
    }
}

impl SdkJudge {
    async fn dispatch(
        &self,
        handle: &LoggingHandle,
        arguments: &RequestMap,
    ) -> Result<Json, JudgeDispatchError> {
        let target = &self.parts.async_target;
        let (start, model) = {
            let mut state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
            // Only a routed attempt sets this flag itself. Without it, failure also delivers to sync loggers.
            state
                .litellm_params
                .insert(target.name().to_owned(), Json::Bool(true));
            (state.start_time, state.model.clone())
        };
        let outcome = target.call(arguments.clone(), Some(handle)).await;
        let times = CallTimes {
            start,
            end: self.parts.clock.now(),
        };
        let error = match outcome {
            Ok(CallOutcome::Response(mut body)) => {
                let update = MetadataUpdate {
                    logging: Some(handle),
                    call_type: target.name(),
                    model: Some(&model),
                    request: arguments,
                    times,
                    answer: None,
                };
                update_answer(self.parts.metadata.as_ref(), &mut body, update).await;
                return Ok(self.logging.served(handle, body, times.end));
            }
            Ok(CallOutcome::ChatStream(_) | CallOutcome::ResponsesStream(_)) => {
                CallError::from(plain_error(SDK_STREAM))
            }
            Err(error) => error,
        };
        self.logging.failed(handle, &error, times).await;
        Err(JudgeDispatchError {
            message: error.to_string(),
        })
    }
}
