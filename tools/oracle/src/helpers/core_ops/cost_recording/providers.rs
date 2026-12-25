use betterlite_core::cost::context::ProviderInference;
use betterlite_models::resolution::ProviderIdentity;

pub(super) struct Inference;

impl ProviderInference for Inference {
    type Failure = FailureText;

    fn inferred_provider(&self, _model: &str) -> Result<ProviderIdentity, FailureText> {
        Ok(ProviderIdentity::Custom("test".to_owned()))
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub(super) struct FailureText(pub(super) String);
