use thiserror::Error;

use crate::api::chat_agentic_loop::error::AgenticLoopError;
use crate::api::chat_agentic_loop::safety::SafetyError;
use crate::api::chat_agentic_loop::settings::SettingsError;

// the errors that end a provider loop; every other hook error is logged inside the loop's guard
#[derive(Debug, Error)]
pub enum ProviderHookError {
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error(transparent)]
    Safety(#[from] SafetyError),
    #[error(transparent)]
    Tools(#[from] AgenticLoopError),
}
