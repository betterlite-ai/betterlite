use betterlite_core::api::responses_provider_selection::prompting::{
    PromptFactoryError, PromptRuntimeError,
};
use betterlite_models::generic_prompt_api::error::{PromptCompileError, PromptFetchError};
use betterlite_prompts::bitbucket::error::{BitBucketFailure, BitBucketPromptError};
use betterlite_prompts::gitlab_prompt_compiler::error::{
    CompileError as GitLabError, GetPromptError,
};
use betterlite_prompts::orchestration::prompt_orchestration::PromptOrchestrationError;

#[must_use]
pub(crate) fn status(error: &PromptRuntimeError) -> u16 {
    match error {
        PromptRuntimeError::Admission(_)
        | PromptRuntimeError::Worker(_)
        | PromptRuntimeError::Logging(_)
        | PromptRuntimeError::UnknownIntegration(_)
        | PromptRuntimeError::Dotprompt(_)
        | PromptRuntimeError::BitBucket(_)
        | PromptRuntimeError::GitLab(_)
        | PromptRuntimeError::Generic(_) => 500,
        PromptRuntimeError::Arguments(_) | PromptRuntimeError::Variables => 400,
        PromptRuntimeError::Compile(PromptOrchestrationError::Compile { source, .. }) => {
            compile_status(source)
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
