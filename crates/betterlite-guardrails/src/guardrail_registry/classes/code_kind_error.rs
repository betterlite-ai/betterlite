use thiserror::Error;

use crate::custom_code::error::CustomCodeGuardrailError;

#[derive(Debug, Error)]
pub enum CodeKindError {
    #[error(transparent)]
    Guardrail(#[from] CustomCodeGuardrailError),
}

impl CodeKindError {
    // LiteLLM skips an initializer's ValueError, while CustomCodeCompilationError is deliberately not one and stops startup
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        match self {
            Self::Guardrail(
                CustomCodeGuardrailError::MissingGuardrailName
                | CustomCodeGuardrailError::MissingCustomCode
                | CustomCodeGuardrailError::NonPositiveTimeout { .. }
                | CustomCodeGuardrailError::TimeoutOutOfRange { .. },
            ) => true,
            Self::Guardrail(
                CustomCodeGuardrailError::Syntax { .. }
                | CustomCodeGuardrailError::CompileFailed { .. }
                | CustomCodeGuardrailError::MissingFunction
                | CustomCodeGuardrailError::NotCallable
                | CustomCodeGuardrailError::Execution { .. }
                | CustomCodeGuardrailError::Timeout { .. }
                | CustomCodeGuardrailError::ExecutionMessage { .. },
            ) => false,
        }
    }
}
