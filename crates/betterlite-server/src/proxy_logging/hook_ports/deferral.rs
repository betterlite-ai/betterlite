use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::inheritance::resolve_policy_guardrails;
use betterlite_policy::registry::PolicyRegistry;

use crate::guardrails::callback_caps::traits::GuardrailEvent;
use crate::guardrails::pipeline_slots::deferral::DeferralContext;
use crate::proxy_logging::state::{ProxyLogging, listed_callbacks};

// B9320's live registry, so a policy an admin adds after startup resolves on the next request
pub struct PolicyDeferral {
    pub policies: Arc<Mutex<PolicyRegistry>>,
    pub logging: Weak<ProxyLogging>,
}

impl DeferralContext for PolicyDeferral {
    // LiteLLM's _guardrails_outside_pipeline resolves with no match context, so every condition counts as met
    fn resolved_policy_guardrails(&self, policy_name: &str) -> Vec<String> {
        let registry = self.policies.lock().unwrap_or_else(PoisonError::into_inner);
        let resolved = resolve_policy_guardrails(policy_name, &registry.policies, None);
        drop(registry);
        resolved.guardrails
    }

    // LiteLLM's _guardrails_run_standalone_pre_call over the request's callback list
    fn standalone_pre_call_guardrails(&self, data: &JsonMap) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        let Some(logging) = self.logging.upgrade() else {
            return names;
        };
        for callback in listed_callbacks(&logging).iter() {
            let Some(guardrail) = callback.guardrail() else {
                continue;
            };
            let Some(guardrail_name) = guardrail.guardrail_name() else {
                continue;
            };
            match guardrail.should_run_guardrail(data, GuardrailEvent::PreCall) {
                Ok(true) => {
                    names.insert(guardrail_name.to_owned());
                }
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    %error,
                    guardrail_name,
                    "the guardrail's pre-call gate failed, so it does not count as running on its own"
                ),
            }
        }
        names
    }
}
