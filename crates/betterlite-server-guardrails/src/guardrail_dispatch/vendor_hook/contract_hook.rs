use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;

use super::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::traits::HookOverrides;

pub struct ContractHook<G> {
    pub guard: G,
    pub class_name: &'static str,
    pub overrides: HookOverrides,
}

impl<G: GuardrailContract + Send + Sync> VendorHook for ContractHook<G> {
    fn class_name(&self) -> &'static str {
        self.class_name
    }

    fn overrides(&self) -> HookOverrides {
        self.overrides
    }

    fn messages_cover_full_request(&self) -> bool {
        self.guard.messages_cover_full_request()
    }

    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        self.guard.streaming_attributes()
    }

    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
        log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(self.guard.apply_guardrail(inputs, data, input_type, log))
    }
}
