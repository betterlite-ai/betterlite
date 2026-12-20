use std::sync::Arc;

use betterlite_guardrails::judge::apply::LLMAsAJudgeGuardrail;
use betterlite_guardrails::judge::initialize::CallbackRegistry;

use super::router_kinds::error::GuardCompletionError;

// LiteLLM's add_litellm_callback; GuardrailClasses registers the class it builds, so an initializer only hands it back here
pub(crate) struct Collected<T>(pub(crate) Option<Arc<T>>);

impl CallbackRegistry<GuardCompletionError>
    for Collected<LLMAsAJudgeGuardrail<GuardCompletionError>>
{
    fn add_litellm_callback(&mut self, guardrail: Arc<LLMAsAJudgeGuardrail<GuardCompletionError>>) {
        self.0 = Some(guardrail);
    }
}
