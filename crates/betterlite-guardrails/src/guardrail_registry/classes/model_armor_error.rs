use crate::guardrail_base::error::GuardrailBaseError;

#[derive(Clone, Debug, thiserror::Error)]
pub enum ModelArmorBuildError {
    #[error(transparent)]
    Base(#[from] GuardrailBaseError),
}

impl ModelArmorBuildError {
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        match self {
            Self::Base(_) => true,
        }
    }
}
