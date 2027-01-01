use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_models::generic_prompt_api::initializer::GenericPromptInitializerError;
use betterlite_prompts::bitbucket::initializer::BitBucketInitializerError;
use betterlite_prompts::dotprompt_compilation::init::factory::DotpromptInitializerError;
use betterlite_prompts::gitlab_prompt_compiler::error::InitializerError as GitLabInitializerError;
use betterlite_prompts::orchestration::prompt_orchestration::PromptOrchestrationError;
use thiserror::Error;

use crate::app::callbacks::catalog::prompt_factory::error::PromptFactoryError;

#[derive(Debug, Error)]
pub enum PromptRuntimeError {
    #[error("no prompt initializer is registered for the integration {0}")]
    UnknownIntegration(String),
    #[error(transparent)]
    Dotprompt(#[from] DotpromptInitializerError),
    #[error(transparent)]
    BitBucket(#[from] BitBucketInitializerError),
    #[error(transparent)]
    GitLab(#[from] GitLabInitializerError),
    #[error(transparent)]
    Generic(#[from] GenericPromptInitializerError),
    #[error("the prompt's params could not be fingerprinted: {0}")]
    Fingerprint(#[from] serde_json::Error),
    #[error("prompt_variables must be an object")]
    Variables,
    #[error("invalid prompt arguments")]
    Arguments(#[from] ResponseRewriteError),
    #[error("could not initialize prompt logging")]
    Logging(#[from] LoggingStateError),
    #[error("the prompt could not be compiled")]
    Compile(#[from] PromptOrchestrationError<PromptFactoryError>),
}
