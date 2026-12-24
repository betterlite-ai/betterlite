mod error;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_server_inference::judge_targets::call::JudgeCall;
use betterlite_server_inference::judge_targets::error::JudgeDispatchError;
use betterlite_server_inference::judge_targets::router::JudgeRouter;
use betterlite_server_inference::judge_targets::sdk::JudgeSdk;
use serde_json::Number;

use self::error::JudgeFault;
use super::answer_body;
use crate::app::inference::completion_target::SetupError;
use crate::app::inference::completion_target::targets::SdkAsyncTarget;
use crate::app::inference::router_completion::RouterPortError;
use crate::proxy_router::handle::RouterHandle;

// Router.resolved_litellm_models and Router.acompletion over the router the proxy holds at call time
pub(crate) struct LiveJudgeRouter {
    pub(crate) handle: Arc<RouterHandle>,
    pub(crate) completion: Result<RouterCompletion, Arc<RouterPortError>>,
}

// litellm.acompletion: the SDK completion for a provider-qualified judge no deployment serves
pub(crate) struct SdkJudge(pub(crate) Result<SdkAsyncTarget, Arc<SetupError>>);

// judge_acompletion's call: model, messages, num_retries, fallbacks on the router path, drop_params, then the judge's own params
fn call_arguments(call: JudgeCall) -> RequestMap {
    let mut arguments = RequestMap::from([
        (String::from("model"), Json::Text(call.model)),
        (String::from("messages"), Json::List(call.messages)),
        (
            String::from("num_retries"),
            Json::Number(Number::from(call.num_retries)),
        ),
    ]);
    if let Some(fallbacks) = call.fallbacks {
        arguments.insert(String::from("fallbacks"), Json::List(fallbacks));
    }
    arguments.insert(String::from("drop_params"), Json::Bool(call.drop_params));
    arguments.extend(call.params);
    arguments
}

#[async_trait]
impl JudgeRouter for LiveJudgeRouter {
    fn resolved_litellm_models(&self, model: &str, team_id: Option<&str>) -> Vec<String> {
        let Some(router) = self.handle.get() else {
            return Vec::new();
        };
        let snapshot = router.catalog_snapshot();
        router
            .catalog_queries(&snapshot)
            .resolved_litellm_models(model, team_id)
            .inspect_err(|error| tracing::debug!(%error, "the judge model lists no litellm models"))
            .unwrap_or_default()
    }

    async fn acompletion(&self, call: JudgeCall) -> Result<Json, JudgeDispatchError> {
        let service = self
            .completion
            .as_ref()
            .map_err(|error| JudgeFault::RouterSetup(Arc::clone(error)))?;
        let answer = Box::pin(service.acompletion(call_arguments(call), None, None))
            .await
            .map_err(|error| JudgeFault::Router(Box::new(error)))?;
        let body = answer_body(answer).await.ok_or(JudgeFault::Streamed)?;
        Ok(*body)
    }
}

// litellm.acompletion answers a body, or a stream the judge cannot read
fn outcome_body(outcome: Result<CallOutcome, CallError>) -> Result<Json, JudgeFault> {
    match outcome {
        Ok(CallOutcome::Response(body)) => Ok(body),
        Ok(CallOutcome::ChatStream(_) | CallOutcome::ResponsesStream(_)) => {
            Err(JudgeFault::Streamed)
        }
        Err(error) => Err(JudgeFault::Sdk(Box::new(error))),
    }
}

#[async_trait]
impl JudgeSdk for SdkJudge {
    async fn acompletion(&self, call: JudgeCall) -> Result<Json, JudgeDispatchError> {
        let target = self
            .0
            .as_ref()
            .map_err(|error| JudgeFault::SdkSetup(Arc::clone(error)))?;
        Ok(outcome_body(target.call(call_arguments(call), None).await)?)
    }
}
