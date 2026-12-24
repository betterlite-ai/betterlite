use std::sync::Arc;

use betterlite_guardrails::custom_code::{
    CallbackRegistry as CustomCodeRegistry, CustomCodeGuardrail,
};
use betterlite_guardrails::javelin::{CallbackRegistry as JavelinRegistry, JavelinGuardrail};
use betterlite_guardrails::judge::apply::LLMAsAJudgeGuardrail;
use betterlite_guardrails::judge::initialize::CallbackRegistry;
use betterlite_guardrails::noma_lifecycle::{NomaCallback, initializer::NomaRegistry};
use betterlite_guardrails::noma_v2::CallbackRegistry as NomaV2Registry;
use betterlite_guardrails::noma_v2::guardrail::NomaV2Guardrail;
use betterlite_guardrails::ovalix::session_identity::Clock;
use betterlite_guardrails::ovalix::{CallbackRegistry as OvalixRegistry, OvalixGuardrail};
use betterlite_guardrails::repello_lifecycle::{
    CallbackRegistry as RepelloRegistry, RepelloAILifecycle,
};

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

impl NomaV2Registry for Collected<NomaV2Guardrail> {
    fn add_litellm_callback(&mut self, guardrail: Arc<NomaV2Guardrail>) {
        self.0 = Some(guardrail);
    }
}

impl NomaRegistry for Collected<NomaCallback> {
    fn add_litellm_callback(&mut self, callback: NomaCallback) {
        self.0 = Some(Arc::new(callback));
    }
}

impl<C: Clock> OvalixRegistry<C> for Collected<OvalixGuardrail<C>> {
    fn add_litellm_callback(&mut self, guardrail: Arc<OvalixGuardrail<C>>) {
        self.0 = Some(guardrail);
    }
}

impl RepelloRegistry for Collected<RepelloAILifecycle> {
    fn add_litellm_callback(&mut self, guardrail: Arc<RepelloAILifecycle>) {
        self.0 = Some(guardrail);
    }
}

impl JavelinRegistry for Collected<JavelinGuardrail> {
    fn add_litellm_callback(&mut self, guardrail: Arc<JavelinGuardrail>) {
        self.0 = Some(guardrail);
    }
}

impl CustomCodeRegistry for Collected<CustomCodeGuardrail> {
    fn add_litellm_callback(&mut self, guardrail: Arc<CustomCodeGuardrail>) {
        self.0 = Some(guardrail);
    }
}
