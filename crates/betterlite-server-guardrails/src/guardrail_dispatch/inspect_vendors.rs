pub(super) mod cisco;
mod common;
pub(super) mod panw;
pub(super) mod purview;
pub(super) mod straiker;
mod tests;
use self::common::{GuardrailFailure, GuardrailValue, LiveGuardrail, Object};
impl LiveGuardrail {
    pub async fn logging_hook(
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
