pub mod error;
mod tests;

use std::sync::Arc;
use std::time::SystemTime;

use betterlite_core::api::decisions_send::format::DecisionsOutput;
use betterlite_guardrails::decision_model_guard::DecisionModelGuardrail;
use betterlite_guardrails::decision_model_guard::call::{DecisionCall, Decisions};
use betterlite_guardrails::decision_model_guard::init::DecisionModelArgs;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_models::judge_primitives::target::JudgeVia;
use futures_util::future::BoxFuture;
use tokio::sync::OnceCell;

use self::error::GuardDecisionsError;
use super::apply_vendors::contract_live;
use super::live::LiveGuardrail;
use super::ports::ClassPorts;

// Boxed futures keep the trait object safe, since the guardrails' Decisions answers with impl Future
pub trait GuardDecisions: Send + Sync {
    fn judge_target(&self, model: &str) -> JudgeVia;

    fn decide<'call>(
        &'call self,
        call: DecisionCall<'call>,
    ) -> BoxFuture<'call, Result<DecisionsOutput, GuardDecisionsError>>;
}

pub type DecisionsSlot = OnceCell<Arc<dyn GuardDecisions>>;

pub struct SlotDecisions(pub Arc<DecisionsSlot>);

impl Decisions for SlotDecisions {
    type Error = GuardDecisionsError;

    fn judge_target(&self, model: &str) -> JudgeVia {
        self.0
            .get()
            .map_or(JudgeVia::Nothing, |calls| calls.judge_target(model))
    }

    async fn decide(&self, call: DecisionCall<'_>) -> Result<DecisionsOutput, Self::Error> {
        let installed = self.0.get().ok_or(GuardDecisionsError::Unfilled)?;
        installed.decide(call).await
    }
}

pub(super) fn build(
    ports: &ClassPorts,
    args: &DecisionModelArgs,
) -> Result<LiveGuardrail, ClassBuildError> {
    let guard = DecisionModelGuardrail::new(
        args.clone(),
        SlotDecisions(Arc::clone(&ports.decisions)),
        SystemTime::now,
        Arc::new(Arc::clone(&ports.sink)),
    )?;
    Ok(contract_live(guard, "DecisionModelGuardrail"))
}
