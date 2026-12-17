use betterlite_policy::startup::PolicyStartupError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PolicyRuntimeError {
    #[error("the policy settings do not convert to startup inputs: {source}")]
    Inputs {
        #[source]
        source: serde_json::Error,
    },
    #[error(transparent)]
    Startup { source: PolicyStartupError },
}
