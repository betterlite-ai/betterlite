pub mod error;

use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::sync::Arc;

use betterlite_config::sections::prompt_repositories::{
    BitBucketRepository, GitLabRepository, ProjectRef,
};
use betterlite_logging::humanloop::http_transport::HttpPromptTransport;
use betterlite_logging::humanloop::logger::HumanloopLogger;
use betterlite_logging::humanloop::prompt_cache::SystemClock;
use betterlite_logging::humanloop::settings::HumanloopSettings;
use betterlite_logging::registry::catalog::langfuse::prompt_management;
use betterlite_prompts::anthropic_cache_callbacks::hook::AnthropicCacheControlHook;
use betterlite_prompts::bitbucket::manager::BitBucketPromptManager;
use betterlite_prompts::bitbucket_client::config::{AuthMethod, BitBucketConfig};
use betterlite_prompts::dotprompt_compilation::global::GlobalPromptDirectory;
use betterlite_prompts::dotprompt_compilation::init::manager::DotpromptManager;
use betterlite_prompts::gitlab_client::config::{GitLabConfig, ProjectId};
use betterlite_prompts::gitlab_prompt_compiler::init::manager::GitLabPromptManager;
use futures_util::FutureExt as _;
use tokio::sync::OnceCell;

use self::error::ArmError;
use super::gitlab_transport::SharedGitLabTransport;
use super::humanloop::HumanloopPrompts;
use super::langfuse::LangfusePrompts;
use super::widened::Widened;
use super::{AgentPrompts, FactoryManager, PromptArm, PromptLoggerFactory};
use crate::routing::prompt_affinity::facts::bundled_facts;
use betterlite_core::api::responses_provider_selection::prompting::PromptFactoryError;

// _init_custom_logger_compatible_class's prompt manager arms, each building the instance init keeps
pub fn build(factory: &PromptLoggerFactory, arm: PromptArm) -> Result<FactoryManager, ArmError> {
    match arm {
        PromptArm::LitellmAgent => Ok(Arc::new(AgentPrompts::<PromptFactoryError> {
            resolver: Arc::clone(&factory.agent),
            errors: PhantomData,
        })),
        // the setting goes in as the constructor's directory, so the config value, never a process global, picks the files
        PromptArm::Dotprompt => {
            let directory = factory.prompt_directory.clone();
            let manager = DotpromptManager::new(
                directory,
                None,
                None,
                None,
                &GlobalPromptDirectory::default(),
            )
            .map_err(ArmError::Dotprompt)?;
            Ok(Arc::new(Widened { backend: manager }))
        }
        PromptArm::Gitlab => gitlab(factory),
        PromptArm::Bitbucket => bitbucket(factory),
        PromptArm::Humanloop => Ok(Arc::new(HumanloopPrompts {
            logger: humanloop(factory)?,
        })),
        PromptArm::Langfuse => {
            let manager = prompt_management(&factory.catalog_inputs).map_err(ArmError::Langfuse)?;
            Ok(Arc::new(LangfusePrompts { manager }))
        }
        PromptArm::AnthropicCacheControlHook => {
            let facts = bundled_facts().map_err(ArmError::CacheFacts)?;
            let hook = AnthropicCacheControlHook {
                environment: factory.environment.clone(),
                global_api_base: None,
                facts,
            };
            Ok(Arc::new(Widened { backend: hook }))
        }
    }
}

// LiteLLM raises before it builds a manager when litellm.global_gitlab_config is unset
fn gitlab(factory: &PromptLoggerFactory) -> Result<FactoryManager, ArmError> {
    let repository = factory.repositories.gitlab.as_ref();
    let config = gitlab_config(repository.ok_or(ArmError::GitLabConfig)?);
    let transport = SharedGitLabTransport {
        client: factory.http.clone(),
    };
    // with no prompt id the build loads no prompt, so it finishes without waiting
    let built = GitLabPromptManager::new(config, None, None, None, transport)
        .now_or_never()
        .ok_or(ArmError::GitLabPending)?;
    let manager = built.map_err(ArmError::GitLab)?;
    Ok(Arc::new(Widened { backend: manager }))
}

fn gitlab_config(repository: &GitLabRepository) -> GitLabConfig {
    let project = repository.project.as_ref().map(|project| match project {
        ProjectRef::Number(number) => ProjectId::Number(*number),
        ProjectRef::Path(path) => ProjectId::Path(path.clone()),
    });
    GitLabConfig {
        project,
        access_token: repository.access_token.clone(),
        auth_method: repository.auth_method.clone(),
        branch: repository.branch.clone(),
        tag: repository.tag.clone(),
        base_url: repository.base_url.clone(),
        prompts_path: repository.prompts_path.clone(),
        folder: repository.folder.clone(),
    }
}

// LiteLLM raises before it builds a manager when litellm.global_bitbucket_config is unset
fn bitbucket(factory: &PromptLoggerFactory) -> Result<FactoryManager, ArmError> {
    let repository = factory.repositories.bitbucket.as_ref();
    let manager = BitBucketPromptManager {
        bitbucket_config: bitbucket_config(repository.ok_or(ArmError::BitBucketConfig)?),
        prompt_id: None,
        transport: factory.http.clone(),
        template_manager: OnceCell::const_new(),
    };
    Ok(Arc::new(Widened { backend: manager }))
}

fn bitbucket_config(repository: &BitBucketRepository) -> BitBucketConfig {
    // AuthMethod's serde names: "basic" is Basic, and every other text sends the bearer token
    let auth_method = repository.auth_method.as_deref().map(|method| {
        if method == "basic" {
            AuthMethod::Basic
        } else {
            AuthMethod::Token
        }
    });
    BitBucketConfig {
        workspace: repository.workspace.clone(),
        repository: repository.repository.clone(),
        access_token: repository.access_token.clone(),
        branch: repository.branch.clone(),
        base_url: repository.base_url.clone(),
        auth_method,
        username: repository.username.clone(),
        unrecognized: BTreeMap::new(),
    }
}

fn humanloop(
    factory: &PromptLoggerFactory,
) -> Result<HumanloopLogger<HttpPromptTransport, SystemClock>, ArmError> {
    let settings = HumanloopSettings::from_environment(&factory.environment)
        .map_err(ArmError::HumanloopSettings)?;
    let transport =
        HttpPromptTransport::new(&factory.http.policy).map_err(ArmError::HumanloopTransport)?;
    Ok(HumanloopLogger::new(
        settings,
        transport,
        SystemClock,
        factory.live_secrets.clone(),
    ))
}
