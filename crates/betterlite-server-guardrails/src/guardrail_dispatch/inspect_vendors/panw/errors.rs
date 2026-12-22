use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::prisma_airs::error::UnifiedError;
use indexmap::IndexMap;
use serde::Serialize;

use crate::guardrail_dispatch::scan_vendors::convert;
pub(crate) fn unified_failure(error: &UnifiedError) -> GuardrailFailure {
    error.detail().map_or_else(
        || GuardrailFailure::Http {
            status: error.status(),
            detail: error.to_string(),
        },
        |detail| object_failure(error.status(), &detail),
    )
}
pub(crate) fn object_failure<T>(status: u16, payload: &T) -> GuardrailFailure
where
    T: Serialize,
{
    match convert::<T, IndexMap<String, GuardrailValue>>(payload) {
        Ok(detail) => GuardrailFailure::HttpObject { status, detail },
        Err(error) => error,
    }
}
