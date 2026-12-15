use betterlite_guardrails::content_filter_guard::error::ContentFilterBuildError;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_policy::template_catalog::TemplateRecord;
use tokio::task::JoinError;

#[derive(Debug, thiserror::Error)]
pub enum RunFailure {
    #[error("content blocked")]
    Blocked { detail: TemplateRecord },
    #[error("{message}")]
    Failed { message: String },
}

#[derive(Debug, thiserror::Error)]
pub(super) enum FilterError {
    #[error("invalid content filter parameter: {0}")]
    Parameter(#[from] serde_json::Error),
    #[error(transparent)]
    Build(#[from] ContentFilterBuildError),
    #[error("could not initialize the content filter")]
    Join(#[from] JoinError),
    #[error("content filter initialization cancelled")]
    Cancelled,
}

impl From<FilterError> for RunFailure {
    fn from(error: FilterError) -> Self {
        Self::Failed {
            message: error.to_string(),
        }
    }
}

impl From<GuardrailFailure> for RunFailure {
    fn from(error: GuardrailFailure) -> Self {
        match error {
            GuardrailFailure::Http { detail, .. } => Self::Blocked {
                detail: TemplateRecord::String(detail),
            },
            GuardrailFailure::HttpObject { detail, .. } => match serde_json::to_value(detail) {
                Ok(value) => Self::Blocked { detail: value },
                Err(source) => Self::Failed {
                    message: source.to_string(),
                },
            },
            other @ (GuardrailFailure::Other(_)
            | GuardrailFailure::ModifyResponse(_)
            | GuardrailFailure::BlockedPii { .. }
            | GuardrailFailure::GuardrailRaised { .. }
            | GuardrailFailure::SensitiveDataRoute(_)
            | GuardrailFailure::Undeliverable(_)) => Self::Failed {
                message: other.to_string(),
            },
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("template previews accept text only")]
pub(super) struct ImageUnsupported;
