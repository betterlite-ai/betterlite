use crate::guardrail_base::error::GuardrailBaseError;

#[derive(Clone, Debug, thiserror::Error)]
pub enum ModelArmorBuildError {
    #[error(transparent)]
    Base(#[from] GuardrailBaseError),
    #[error("the project_id field must be a string")]
    ProjectId,
    #[error("the timeout field must be a non-negative number of seconds")]
    Timeout,
}

impl ModelArmorBuildError {
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        match self {
            Self::Base(_) | Self::ProjectId | Self::Timeout => true,
        }
    }
}
