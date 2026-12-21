use super::super::common::{GuardrailFailure, GuardrailValue, IndexMap, Serialize, convert_json};
use betterlite_guardrails::prisma_airs::error::UnifiedError;
pub(crate) fn unified_failure(error: &UnifiedError) -> GuardrailFailure {
    match error.detail() {
        Some(detail) => object_failure(error.status(), &detail),
        None => GuardrailFailure::Http {
            status: error.status(),
            detail: error.to_string(),
        },
    }
}
pub(crate) fn object_failure<T: Serialize>(status: u16, payload: &T) -> GuardrailFailure {
    match convert_json::<IndexMap<String, GuardrailValue>, _>(payload) {
        Ok(detail) => GuardrailFailure::HttpObject { status, detail },
        Err(error) => error,
    }
}
