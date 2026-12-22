pub(super) mod cisco;
mod fields;
mod hooks;
pub(super) mod panw;
pub(super) mod purview;
pub(super) mod straiker;
mod stream_buffer;
mod tests;
use super::live::LiveGuardrail;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::Object;

impl LiveGuardrail {
    pub(super) async fn logging_hook(
        &self,
        kwargs: &mut Object,
        result: &mut GuardrailValue,
        call_type: &str,
    ) -> Result<(), GuardrailFailure> {
        let Self::Vendor(hook) = self else {
            return Ok(());
        };
        hook.logging_hook(kwargs, result, call_type).await
    }
}
