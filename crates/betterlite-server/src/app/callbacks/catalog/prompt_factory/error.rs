use std::io;

use betterlite_logging::humanloop::http_transport::HttpTransportError;
use betterlite_logging::humanloop::logger::HumanloopError;
use betterlite_logging::langfuse_prompt_management::LangfusePromptManagementError;
use betterlite_models::generic_prompt_api::error::PromptCompileError;
use betterlite_prompts::anthropic_cache_callbacks::error::CacheControlCallbackError;
use betterlite_prompts::bitbucket::error::BitBucketPromptError;
use betterlite_prompts::dotprompt_compilation::compile::CompileError as DotpromptError;
use betterlite_prompts::gitlab_prompt_compiler::error::CompileError as GitLabError;
use thiserror::Error;
use tokio::sync::AcquireError;
use tokio::task::JoinError;

// B8560's dispatch takes one error type, so each manager's compile error widens into this one
#[derive(Debug, Error)]
pub enum PromptFactoryError {
    #[error("the prompt loader is closing")]
    Admission(#[from] AcquireError),
    #[error("the prompt worker failed")]
    Worker(#[from] JoinError),
    #[error(transparent)]
    Dotprompt(#[from] Box<DotpromptError>),
    #[error(transparent)]
    GitLab(#[from] Box<GitLabError>),
    #[error(transparent)]
    BitBucket(#[from] BitBucketPromptError),
    #[error(transparent)]
    Humanloop(#[from] HumanloopError<HttpTransportError>),
    #[error(transparent)]
    Langfuse(#[from] LangfusePromptManagementError),
    #[error(transparent)]
    CacheControl(#[from] CacheControlCallbackError),
    #[error(transparent)]
    Generic(#[from] PromptCompileError<io::Error>),
}
