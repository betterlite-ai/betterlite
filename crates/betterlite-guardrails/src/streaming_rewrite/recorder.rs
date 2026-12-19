use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Mutex, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::traits::NamedGuardrail;

use crate::generic_guardrail_contracts::GuardrailInputType;
use crate::guardrail_base::contract::GuardrailContract;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};

// The scan the legacy adapter rescans through; LiteLLM's _ScannedTextRecorder
pub struct ScannedTextRecorder {
    pub guardrail_name: String,
    pub inputs: Mutex<Option<GuardrailApiInputs>>,
}

impl NamedGuardrail for ScannedTextRecorder {
    fn guardrail_name(&self) -> Option<&str> {
        Some(&self.guardrail_name)
    }
}

impl GuardrailContract for ScannedTextRecorder {
    fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        _request_data: &mut BTreeMap<String, GuardrailValue>,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        {
            let mut stored = self.inputs.lock().unwrap_or_else(PoisonError::into_inner);
            *stored = Some(inputs.clone());
        };
        ready(Ok(inputs))
    }
}
