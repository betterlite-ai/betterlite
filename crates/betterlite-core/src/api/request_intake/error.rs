use thiserror::Error;

use crate::api::request_guardrail_policy::error::RequestGuardrailPolicyError;
use crate::api::request_headers::error::RequestHeadersError;
use crate::api::request_metadata_safety::error::RequestMetadataSafetyError;
use crate::api::request_model_overrides::error::RequestModelOverridesError;
use crate::api::request_principal_metadata::error::RequestPrincipalMetadataError;
use crate::api::request_setup_options::error::RequestSetupOptionsError;

// what the HTTP mapper reads off a failed intake; the wire envelope belongs to the route
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntakeErrorFacts {
    pub status: u16,
    pub error_type: &'static str,
    pub param: Option<String>,
    pub code: &'static str,
}

#[derive(Debug, Error)]
pub enum RequestIntakeError {
    #[error(transparent)]
    Metadata(#[from] RequestMetadataSafetyError),
    #[error(transparent)]
    Headers(#[from] RequestHeadersError),
    #[error(transparent)]
    Setup(#[from] RequestSetupOptionsError),
    #[error(transparent)]
    Principal(#[from] RequestPrincipalMetadataError),
    #[error(transparent)]
    Overrides(#[from] RequestModelOverridesError),
    #[error(transparent)]
    Guardrails(#[from] RequestGuardrailPolicyError),
}

fn from_parts(
    status: u16,
    error_type: &'static str,
    param: Option<&str>,
    code: &'static str,
) -> IntakeErrorFacts {
    IntakeErrorFacts {
        status,
        error_type,
        param: param.map(str::to_owned),
        code,
    }
}

impl RequestIntakeError {
    #[must_use]
    pub fn facts(&self) -> IntakeErrorFacts {
        match self {
            Self::Metadata(error) => {
                let facts = error.facts();
                from_parts(facts.status, facts.error_type, facts.param, facts.code)
            }
            Self::Setup(error) => {
                let facts = error.facts();
                from_parts(facts.status, facts.error_type, facts.param, facts.code)
            }
            Self::Guardrails(error) => {
                let facts = error.facts();
                from_parts(facts.status, facts.error_type, facts.param, facts.code)
            }
            Self::Overrides(error) => {
                let facts = error.facts();
                IntakeErrorFacts {
                    status: facts.status,
                    error_type: facts.error_type,
                    param: facts.param,
                    code: facts.code,
                }
            }
            // a malformed numeric header is the caller's request; a cache directive LiteLLM cannot split is ours
            Self::Headers(
                RequestHeadersError::Number { .. } | RequestHeadersError::Integer { .. },
            ) => from_parts(400, "invalid_request_error", None, "400"),
            Self::Headers(
                RequestHeadersError::CacheControl { .. } | RequestHeadersError::Encode { .. },
            )
            | Self::Principal(_) => from_parts(500, "internal_server_error", None, "500"),
        }
    }
}
