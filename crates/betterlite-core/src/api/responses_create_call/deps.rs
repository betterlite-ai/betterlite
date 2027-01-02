use crate::api::responses_provider_selection::prompting::{PromptFactoryError, PromptRuntimeError};
use betterlite_logging::humanloop::logger::HumanloopError;
use betterlite_logging::langfuse_prompt_management::LangfusePromptManagementError as LangfuseError;
use betterlite_models::generic_prompt_api::error::{PromptCompileError, PromptFetchError};
use betterlite_prompts::bitbucket::error::{BitBucketFailure, BitBucketPromptError};
use betterlite_prompts::bitbucket_prompt_manager::error::ManagerError as BitbucketManager;
use betterlite_prompts::dotprompt_compilation::compile::{
    CompileError as DotpromptError, CompileFailure,
};
use betterlite_prompts::dotprompt_templates::render::RenderError;
use betterlite_prompts::gitlab_prompt_compiler::error::{
    CompileError as GitLabError, GetPromptError,
};
use betterlite_prompts::gitlab_templates::error::ManagerError as GitLabManager;
use betterlite_prompts::orchestration::prompt_orchestration::PromptOrchestrationError;

use std::future::Future;
use std::pin::Pin;

use async_trait::async_trait;

use crate::api::responses_agentic_execution::executor::ContinuationExecutor;
use crate::api::responses_compact_http::service::ClientSource;
use crate::api::responses_create::bridge::Created;
use crate::api::responses_create::call::ResponsesCreateCall;
use crate::api::responses_create::deps::{CreateConfigFactory, ResponsesCreateDeps};
use crate::api::responses_create::error::CreateError;
use crate::api::responses_create::execute::create;
use crate::api::responses_create_http::service::CreateTransport;
use crate::api::responses_hook_policy::callbacks::DeploymentHookDispatcher;
use crate::api::responses_provider_selection::prompting::{
    HookRequest, MergeAnswer, MergeRequest, PromptManagerError,
};
use crate::api::responses_provider_selection::provider_config::ConfigLookup;
use crate::api::responses_provider_selection::resolution::ModelResolver;
use betterlite_logging::logging_pre_post::context::LogContext;

// LiteLLMLoggingObj.should_run_prompt_management_hooks and its async merge hook, behind a port the per-call dispatch fills
#[async_trait]
pub trait AsyncPromptPort: Send + Sync {
    fn runs_prompt_hooks(&self, request: &HookRequest<'_>) -> bool;

    async fn async_merge_prompt(
        &self,
        request: &MergeRequest<'_>,
    ) -> Result<MergeAnswer, PromptManagerError>;
}

// the ports aresponses reads itself: provider detection, the bridge decision and the async prompt hook
pub struct AsyncCreateDeps<'deps> {
    pub resolver: &'deps (dyn ModelResolver + Send + Sync),
    pub lookup: &'deps (dyn ConfigLookup + Send + Sync),
    pub prompts: Option<&'deps dyn AsyncPromptPort>,
}

// what the sync call left behind: a response (or None), or the coroutine aresponses awaits exactly once
pub type PendingCreate<'call, Context> =
    Pin<Box<dyn Future<Output = Result<Option<Created<Context>>, CreateError>> + Send + 'call>>;

pub enum CreateReturn<'call, Context> {
    Completed(Option<Created<Context>>),
    Pending(PendingCreate<'call, Context>),
}

// the synchronous responses call aresponses hands its converted arguments to
pub trait SyncHandoff<Context>: Send + Sync {
    fn handoff<'call>(
        &'call self,
        call: &'call ResponsesCreateCall,
        context: Context,
        log: &'call mut LogContext<'_, '_>,
    ) -> CreateReturn<'call, Context>
    where
        Context: 'call;
}

// B1078's create behind the handoff, so the production entry awaits the whole sync execution once
pub struct CreateExecution<'deps, S, F, D: ?Sized, E: ?Sized, Context>
where
    S: ClientSource,
    Context: Send,
{
    pub deps: &'deps ResponsesCreateDeps<'deps, S, F, D, E, Context>,
}

impl<S, F, D, E, Context> SyncHandoff<Context> for CreateExecution<'_, S, F, D, E, Context>
where
    S: ClientSource<Client: CreateTransport>,
    F: CreateConfigFactory,
    D: DeploymentHookDispatcher + ?Sized,
    E: ContinuationExecutor + ?Sized,
    Context: Send,
{
    fn handoff<'call>(
        &'call self,
        call: &'call ResponsesCreateCall,
        context: Context,
        log: &'call mut LogContext<'_, '_>,
    ) -> CreateReturn<'call, Context>
    where
        Context: 'call,
    {
        let deps = self.deps;
        CreateReturn::Pending(Box::pin(async move {
            create(deps, call, context, log).await.map(Some)
        }))
    }
}

#[must_use]
pub const fn prompt_status(error: &PromptRuntimeError) -> u16 {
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

const fn compile_status(source: &PromptFactoryError) -> u16 {
    match source {
        PromptFactoryError::Worker(_)
        | PromptFactoryError::Admission(_)
        | PromptFactoryError::Generic(PromptCompileError::Fetch {
            source:
                PromptFetchError::Transport { .. }
                | PromptFetchError::Status { .. }
                | PromptFetchError::Parse { .. },
            ..
        })
        | PromptFactoryError::Humanloop(HumanloopError::SecretRead { .. })
        | PromptFactoryError::Langfuse(
            LangfuseError::Logger(_) | LangfuseError::Client(_) | LangfuseError::TraceCache(_),
        ) => 500,
        PromptFactoryError::Humanloop(HumanloopError::Fetch(_))
        | PromptFactoryError::Langfuse(LangfuseError::Rest(_))
        | PromptFactoryError::BitBucket(BitBucketPromptError::Compile {
            source:
                BitBucketFailure::Manager(
                    BitbucketManager::Client(_)
                    | BitbucketManager::Fetch { .. }
                    | BitbucketManager::Parse { .. },
                ),
            ..
        }) => 502,
        PromptFactoryError::GitLab(cause) => gitlab_status(cause),
        PromptFactoryError::Dotprompt(cause) => dotprompt_status(cause),
        PromptFactoryError::Generic(_)
        | PromptFactoryError::BitBucket(_)
        | PromptFactoryError::Humanloop(_)
        | PromptFactoryError::Langfuse(_)
        | PromptFactoryError::CacheControl(_) => 400,
    }
}

const fn dotprompt_status(error: &DotpromptError) -> u16 {
    match error {
        DotpromptError::Compile { source, .. } => match source {
            CompileFailure::Render(RenderError::Template { .. }) => 500,
            CompileFailure::Render(
                RenderError::NotFound { .. }
                | RenderError::Validation(_)
                | RenderError::TemplateTooLarge
                | RenderError::OutputTooLarge,
            )
            | CompileFailure::Manager(_)
            | CompileFailure::NotFound { .. } => 400,
        },
        DotpromptError::PromptIdRequired => 400,
    }
}

const fn gitlab_status(cause: &GitLabError) -> u16 {
    match cause {
        GitLabError::Compile {
            source: GetPromptError::Manager(GitLabManager::Client(_) | GitLabManager::Load { .. }),
            ..
        } => 502,
        GitLabError::Compile { .. } | GitLabError::PromptIdRequired => 400,
    }
}
