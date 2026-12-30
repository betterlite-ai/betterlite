mod error;
mod tests;

use std::sync::Arc;
use std::time::Duration;

use betterlite_core::api::decisions_send::format::DecisionsOutput;
use betterlite_core::decisions::DecisionsArgs;
use betterlite_core::routes::CallType;
use betterlite_guardrails::decision_model_guard::call::{DecisionCall, Route};
use betterlite_models::decisions::openai::DecisionQuestion;
use betterlite_models::decisions::{Extra, Json};
use betterlite_models::judge_primitives::provider_qualified::ProviderCache;
use betterlite_models::judge_primitives::target::JudgeVia;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_server_guardrails::guardrail_dispatch::decisions::GuardDecisions;
use betterlite_server_guardrails::guardrail_dispatch::decisions::error::GuardDecisionsError;
use betterlite_server_inference::judge_targets::dispatcher::JudgeResolver;
use betterlite_server_inference::judge_targets::judge_target;
use betterlite_server_inference::judge_targets::router::JudgeRouter;
use futures_util::future::BoxFuture;
use serde::Serialize;
use serde_json::Number;

use self::error::DecideFault;
use super::completion::JudgeLookup;
use crate::app::inference::router_calls::decisions::executors::openai_decision;
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::state::ServerState;

const NUM_RETRIES: &str = "num_retries";

// decision_model._call_decisions: judge_target picks llm_router.adecisions or litellm.adecisions on every call
struct RouterGuardDecisions {
    judge: Arc<JudgeLookup>,
    calls: RouterCalls,
}

// Router.adecisions' keyword arguments in _call_decisions' order; the router reads the timeout only when the guardrail sets one
#[derive(Serialize)]
struct RouterDecisions<'call> {
    model: &'call str,
    input: &'call str,
    questions: &'call [DecisionQuestion],
    num_retries: u32,
    fallbacks: [String; 0],
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout: Option<f64>,
}

// The guardrail falls to its unreachable_fallback while the slot is empty, so a failed build only logs
pub(super) fn start(state: &Arc<ServerState>, judge: Arc<JudgeLookup>) {
    let calls = match router_calls(state) {
        Ok(calls) => calls,
        Err(error) => {
            tracing::error!(%error, "the guardrail decisions client could not be built");
            return;
        }
    };
    let decisions: Arc<dyn GuardDecisions> = Arc::new(RouterGuardDecisions { judge, calls });
    let slot = state.shared.guardrails.classes.decisions();
    if slot.set(decisions).is_err() {
        tracing::error!("the guardrail decisions client was already set");
    }
}

// litellm.adecisions' arguments; it takes num_retries through its **kwargs
fn sdk_arguments(
    call: &DecisionCall<'_>,
    timeout: Option<Duration>,
) -> Result<DecisionsArgs, DecideFault> {
    let questions: Json = serde_json::to_value(call.questions)
        .and_then(serde_json::from_value)
        .map_err(DecideFault::Arguments)?;
    let retries = Json::Number(Number::from(call.num_retries));
    Ok(DecisionsArgs {
        model: call.model.to_owned(),
        input: Some(Json::Text(call.input.to_owned())),
        questions: Some(questions),
        safety_identifier: None,
        api_key: None,
        api_base: None,
        timeout,
        custom_llm_provider: None,
        extra_headers: None,
        kwargs: Extra::from([(String::from(NUM_RETRIES), retries)]),
    })
}

impl RouterGuardDecisions {
    async fn send(&self, call: &DecisionCall<'_>) -> Result<DecisionsOutput, DecideFault> {
        let timeout = call
            .timeout
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(DecideFault::Timeout)?;
        match call.route {
            Route::Router { fallbacks: [] } => self.through_router(call, timeout).await,
            Route::Sdk => Box::pin(
                self.calls
                    .decisions
                    .send(sdk_arguments(call, timeout)?, None),
            )
            .await
            .map_err(DecideFault::Sdk),
        }
    }

    // the guardrail passes num_retries 0 and no fallbacks, so one failed upstream call is its answer
    async fn through_router(
        &self,
        call: &DecisionCall<'_>,
        timeout: Option<Duration>,
    ) -> Result<DecisionsOutput, DecideFault> {
        let arguments = RouterDecisions {
            model: call.model,
            input: call.input,
            questions: call.questions,
            num_retries: call.num_retries,
            fallbacks: [],
            timeout: timeout.as_ref().map(Duration::as_secs_f64),
        };
        let request: RequestMap = serde_json::to_value(arguments)
            .and_then(serde_json::from_value)
            .map_err(DecideFault::Arguments)?;
        let adecisions = <&str>::from(CallType::Adecisions);
        let outcome = Box::pin(self.calls.generic.dispatch_generic_call_type(
            adecisions,
            request,
            &AttemptScope::default(),
        ))
        .await
        .map_err(DecideFault::Router)?;
        let response = openai_decision(outcome).map_err(DecideFault::Router)?;
        Ok(DecisionsOutput::OpenAi(response))
    }
}

impl GuardDecisions for RouterGuardDecisions {
    fn judge_target(&self, model: &str) -> JudgeVia {
        let current = self.judge.router.handle.get();
        let snapshot = current.as_ref().map_or_else(
            || self.judge.tables.model_cost.load(),
            |router| router.lookup.model_cost.load(),
        );
        let context = current.as_ref().map_or_else(
            || self.judge.tables.context(&snapshot),
            |router| router.lookup.resolution(&snapshot),
        );
        // a provider cache answers for one resolution context, and the router behind this one can change between calls
        let cache = ProviderCache::default();
        let live: &dyn JudgeRouter = &self.judge.router;
        let resolver = JudgeResolver {
            router: current.is_some().then_some(live),
            cache: &cache,
            context: &context,
        };
        // the decision model asks with no team id, unlike the judge guardrail
        judge_target(&resolver, model, None).via
    }

    fn decide<'call>(
        &'call self,
        call: DecisionCall<'call>,
    ) -> BoxFuture<'call, Result<DecisionsOutput, GuardDecisionsError>> {
        Box::pin(async move {
            self.send(&call)
                .await
                .map_err(|fault| GuardDecisionsError::Upstream {
                    source: Box::new(fault),
                })
        })
    }
}
