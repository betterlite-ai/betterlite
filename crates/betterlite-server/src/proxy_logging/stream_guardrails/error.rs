use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pipeline_slots::model_guardrails::ModelGuardrailsError;

#[derive(Debug, thiserror::Error)]
pub enum StreamPartsError {
    #[error("the stream guardrail parts are already installed")]
    AlreadyInstalled,
}

#[derive(Debug, thiserror::Error)]
pub enum StreamDataError {
    #[error("the stream's request data did not convert between its JSON and guardrail forms")]
    Convert(#[from] ProxyHookError),
    #[error(transparent)]
    ModelGuardrails(#[from] ModelGuardrailsError),
}
