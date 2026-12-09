use thiserror::Error;

use crate::api::request_guardrail_policy::error::RequestGuardrailPolicyError;
use crate::api::request_model_overrides::error::RequestModelOverridesError;

// the tail's two failing stages keep their own error types, so the wire facts stay the stage's answer
#[derive(Debug, Error)]
pub enum RequestSetupError {
    #[error(transparent)]
    Guardrails(#[from] RequestGuardrailPolicyError),
    #[error(transparent)]
    Overrides(#[from] RequestModelOverridesError),
}

// what the handler mapper reads off the failure; the HTTP envelope is the mapper's answer
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestSetupErrorFacts {
    pub status: u16,
    pub error_type: &'static str,
    pub param: Option<String>,
    pub code: &'static str,
}

impl RequestSetupError {
    #[must_use]
    pub fn facts(&self) -> RequestSetupErrorFacts {
        match self {
            Self::Guardrails(error) => {
                let facts = error.facts();
                RequestSetupErrorFacts {
                    status: facts.status,
                    error_type: facts.error_type,
                    param: facts.param.map(str::to_owned),
                    code: facts.code,
                }
            }
            Self::Overrides(error) => {
                let facts = error.facts();
                RequestSetupErrorFacts {
                    status: facts.status,
                    error_type: facts.error_type,
                    param: facts.param,
                    code: facts.code,
                }
            }
        }
    }
}
