use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_models::generic_prompt_api::error::{PromptCompileError, PromptFetchError};
use betterlite_models::generic_prompt_api::initializer::GenericPromptInitializerError;
use betterlite_prompts::bitbucket::error::{BitBucketFailure, BitBucketPromptError};
use betterlite_prompts::bitbucket::initializer::BitBucketInitializerError;
use betterlite_prompts::dotprompt_compilation::init::factory::DotpromptInitializerError;
use betterlite_prompts::gitlab_prompt_compiler::error::InitializerError as GitLabInitializerError;
use betterlite_prompts::gitlab_prompt_compiler::error::{
    CompileError as GitLabError, GetPromptError,
};
use betterlite_prompts::orchestration::prompt_orchestration::PromptOrchestrationError;
use thiserror::Error;
use tokio::sync::AcquireError;
use tokio::task::JoinError;

use crate::app::callbacks::catalog::prompt_factory::error::PromptFactoryError;

#[derive(Debug, Error)]
pub enum PromptRuntimeError {
    #[error("the prompt loader is closing")]
    Admission(#[from] AcquireError),
    #[error("the prompt worker failed")]
    Worker(#[from] JoinError),
    #[error("no prompt initializer is registered for the integration {0}")]
    UnknownIntegration(String),
    #[error("could not initialize the dotprompt prompt manager")]
    Dotprompt(#[from] DotpromptInitializerError),
    #[error("could not initialize the Bitbucket prompt manager")]
    BitBucket(#[from] BitBucketInitializerError),
    #[error("could not initialize the GitLab prompt manager")]
    GitLab(#[from] GitLabInitializerError),
    #[error("could not initialize the generic prompt manager")]
    Generic(#[from] GenericPromptInitializerError),
    #[error("prompt_variables must be an object")]
    Variables,
    #[error("invalid prompt arguments")]
    Arguments(#[from] ResponseRewriteError),
    #[error("could not initialize prompt logging")]
    Logging(#[from] LoggingStateError),
    #[error("the prompt could not be compiled")]
    Compile(#[from] PromptOrchestrationError<PromptFactoryError>),
}

impl PromptRuntimeError {
    #[must_use]
    pub(crate) fn status(&self) -> u16 {
        match self {
            Self::Admission(_)
            | Self::Worker(_)
            | Self::Logging(_)
            | Self::UnknownIntegration(_)
            | Self::Dotprompt(_)
            | Self::BitBucket(_)
            | Self::GitLab(_)
            | Self::Generic(_) => 500,
            Self::Arguments(_) | Self::Variables => 400,
            Self::Compile(PromptOrchestrationError::Compile { source, .. }) => {
                compile_status(source)
            }
        }
    }
}

fn compile_status(source: &PromptFactoryError) -> u16 {
    match source {
        PromptFactoryError::Worker(_) | PromptFactoryError::Admission(_) => 500,
        PromptFactoryError::Generic(PromptCompileError::Fetch {
            source:
                PromptFetchError::Transport { .. }
                | PromptFetchError::Status { .. }
                | PromptFetchError::Parse { .. },
            ..
        })
        | PromptFactoryError::BitBucket(BitBucketPromptError::Compile {
            source: BitBucketFailure::Manager(_),
            ..
        }) => 502,
        PromptFactoryError::GitLab(cause)
            if matches!(
                cause.as_ref(),
                GitLabError::Compile {
                    source: GetPromptError::Manager(_),
                    ..
                }
            ) =>
        {
            502
        }
        PromptFactoryError::GitLab(_)
        | PromptFactoryError::Generic(_)
        | PromptFactoryError::BitBucket(_)
        | PromptFactoryError::Humanloop(_)
        | PromptFactoryError::Langfuse(_)
        | PromptFactoryError::Dotprompt(_)
        | PromptFactoryError::CacheControl(_) => 400,
    }
}
