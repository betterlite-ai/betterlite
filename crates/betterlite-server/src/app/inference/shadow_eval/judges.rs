use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_server_inference::judge_targets::call::JudgeCall;
use betterlite_server_inference::judge_targets::error::JudgeDispatchError;
use betterlite_server_inference::judge_targets::router::JudgeRouter;
use betterlite_server_inference::judge_targets::sdk::JudgeSdk;
use betterlite_server_ops::policy_catalog_routes::sdk::SdkSuggestModel;
use serde_json::Number;

use super::router_call::{keyword_arguments, routed_body};
use crate::state::ServerState;

const ROUTER_STREAM: &str = "the judge router call answered a stream";
const SDK_STREAM: &str = "the judge SDK call answered a stream";

// the router judge keeps the router it was resolved from, so one judge call never mixes two routers
pub struct RouterJudge {
    pub router: Arc<ProxyRouter>,
    pub completion: RouterCompletion,
}

// litellm.acompletion for a public model name no deployment serves
pub struct SdkJudge {
    pub completion: Arc<SdkSuggestModel>,
}

// judge_acompletion's two arms: the same request and error text, sent through a different dispatcher
enum JudgeArm<'arm> {
    Router(&'arm RouterCompletion),
    Sdk(&'arm SdkSuggestModel),
}

#[must_use]
pub fn judge_sdk(state: &ServerState) -> SdkJudge {
    SdkJudge {
        completion: Arc::new(SdkSuggestModel::new(
            state.shared.http.clone(),
            state.shared.environment.clone(),
        )),
    }
}

// judge_acompletion's keywords for both arms; the SDK arm holds no fallbacks, and LiteLLM passes none there
pub(super) fn judge_arguments(call: JudgeCall) -> Result<RequestMap, JudgeDispatchError> {
    let mut fixed = RequestMap::from([
        (String::from("model"), Json::Text(call.model)),
        (String::from("messages"), Json::List(call.messages)),
        (
            String::from("num_retries"),
            Json::Number(Number::from(call.num_retries)),
        ),
    ]);
    if let Some(fallbacks) = call.fallbacks {
        fixed.insert(String::from("fallbacks"), Json::List(fallbacks));
    }
    fixed.insert(String::from("drop_params"), Json::Bool(call.drop_params));
    keyword_arguments(fixed, call.params).map_err(|error| JudgeDispatchError {
        message: error.to_string(),
    })
}

async fn judge_dispatch(arm: JudgeArm<'_>, call: JudgeCall) -> Result<Json, JudgeDispatchError> {
    let arguments = judge_arguments(call)?;
    let message = match arm {
        JudgeArm::Router(completion) => {
            match routed_body(completion, arguments, ROUTER_STREAM).await {
                Ok(body) => return Ok(body),
                Err(error) => error.to_string(),
            }
        }
        JudgeArm::Sdk(model) => match Box::pin(model.acompletion(arguments)).await {
            Ok(CallOutcome::Response(body)) => return Ok(body),
            Ok(CallOutcome::ChatStream(_) | CallOutcome::ResponsesStream(_)) => {
                SDK_STREAM.to_owned()
            }
            Err(error) => error.to_string(),
        },
    };
    Err(JudgeDispatchError { message })
}

#[async_trait]
impl JudgeRouter for RouterJudge {
    fn resolved_litellm_models(&self, model: &str, team_id: Option<&str>) -> Vec<String> {
        let snapshot = self.router.catalog_snapshot();
        let queries = self.router.catalog_queries(&snapshot);
        match queries.resolved_litellm_models(model, team_id) {
            Ok(models) => models,
            Err(error) => {
                tracing::debug!(%error, model, "the judge model's router lookup failed");
                Vec::new()
            }
        }
    }

    async fn acompletion(&self, call: JudgeCall) -> Result<Json, JudgeDispatchError> {
        judge_dispatch(JudgeArm::Router(&self.completion), call).await
    }
}

#[async_trait]
impl JudgeSdk for SdkJudge {
    async fn acompletion(&self, call: JudgeCall) -> Result<Json, JudgeDispatchError> {
        judge_dispatch(JudgeArm::Sdk(&self.completion), call).await
    }
}
