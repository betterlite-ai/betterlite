use std::sync::Arc;

use async_trait::async_trait;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_registry::callback::GuardrailCallback;
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_server_guardrails::guardrail_dispatch::classes::GuardrailClasses;
use betterlite_server_guardrails::guardrails::catalog_apply::ports::{Body, GuardrailRunner};

// The registry answers the callback record, and the class the lifespan built under its name runs it
pub(super) struct HeldClasses(pub(super) Arc<GuardrailClasses<DatabaseGuardrailRows>>);

#[async_trait]
impl GuardrailRunner for HeldClasses {
    async fn apply_guardrail(
        &self,
        callback: &GuardrailCallback,
        inputs: GuardrailApiInputs,
        request_data: &mut Body,
        input_type: GuardrailInputType,
    ) -> Result<GuardrailApiInputs, GuardrailFailure> {
        let name = callback
            .base
            .settings
            .guardrail_name
            .as_deref()
            .unwrap_or_default();
        let Some(held) = self.0.by_name(name).await else {
            return Err(GuardrailFailure::Other(format!(
                "Guardrail '{name}' has no initialized class"
            )));
        };
        held.apply_guardrail(inputs, request_data, input_type, None)
            .await
    }
}
