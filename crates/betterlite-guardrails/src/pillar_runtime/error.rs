use std::time::TryFromFloatSecsError;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum PillarRuntimeError {
    #[error(
        "Couldn't get Pillar API key, either set the `PILLAR_API_KEY` in the environment or pass it as a parameter to the guardrail in the config file"
    )]
    MissingApiKey,
    #[error("the Pillar timeout is not a representable duration")]
    Timeout(#[from] TryFromFloatSecsError),
}
