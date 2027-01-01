use std::sync::{Arc, PoisonError};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock as _};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_server_inference::judge_targets::call::JudgeCall;
use betterlite_server_inference::judge_targets::error::JudgeDispatchError;
use betterlite_server_inference::judge_targets::router::JudgeRouter;
use betterlite_server_inference::judge_targets::sdk::JudgeSdk;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;

use super::ShadowRoutersError;
use super::router_call::{leg_handle, routed_body};
use super::sdk_call::{ASYNC_CALL, direct_target, sdk_acompletion};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_completion::RouterPortError;
use crate::app::inference::router_completion::chat_target::ChatTarget;
use crate::state::ServerState;

const ROUTER_STREAM: &str = "the judge router call answered a stream";
const SDK_STREAM: &str = "the judge SDK call answered a stream";

// the router judge keeps the router it was resolved from, so one judge call never mixes two routers
pub struct RouterJudge {
    pub(crate) router: Arc<ProxyRouter>,
    pub(crate) completion: RouterCompletion,
    pub(crate) logging: Arc<OwnCallLogging>,
}

// litellm.acompletion for a public model name no deployment serves
pub struct SdkJudge {
    target: ChatTarget,
    metadata: AttemptMetadata,
    runtime: Runtime,
    logging: Arc<OwnCallLogging>,
}

enum JudgeArm<'arm> {
    Router(&'arm RouterJudge),
    Sdk(&'arm SdkJudge),
}

pub fn judge_sdk(state: &Arc<ServerState>) -> Result<SdkJudge, ShadowRoutersError> {
    let calls = state.chat_calls().map_err(RouterPortError::Calls)?;
    Ok(SdkJudge {
        target: direct_target(state, calls),
        metadata: router_metadata(state)
            .map_err(|error| ShadowRoutersError::Metadata(Box::new(error)))?,
        runtime: Runtime {
            start: Instant::now(),
        },
        logging: Arc::new(OwnCallLogging::for_server(state)?),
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
        JudgeArm::Sdk(judge) => match leg_handle(&judge.logging, &mut arguments) {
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
        let (start, model) = {
            let state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
            (state.start_time, state.model.clone())
        };
        let outcome = sdk_acompletion(&self.target, &self.runtime, handle, arguments).await;
        let times = CallTimes {
            start,
            end: self.runtime.now(),
        };
        let error = match outcome {
            Ok(CallOutcome::Response(mut body)) => {
                let update = MetadataUpdate {
                    logging: Some(handle),
                    call_type: ASYNC_CALL,
                    model: Some(&model),
                    request: arguments,
                    times,
                    answer: None,
                };
                update_answer(&self.metadata, &mut body, update).await;
                let result = SuccessResult::Chat(body.clone());
                self.logging.served(handle, result, times.end);
                return Ok(body);
            }
            Ok(CallOutcome::ChatStream(_) | CallOutcome::ResponsesStream(_)) => {
                CallError::from(plain_error(SDK_STREAM))
            }
            Err(error) => error,
        };
        self.logging
            .failed(handle, &error, times.start, times.end)
            .await;
        Err(JudgeDispatchError {
            message: error.to_string(),
        })
    }
}
