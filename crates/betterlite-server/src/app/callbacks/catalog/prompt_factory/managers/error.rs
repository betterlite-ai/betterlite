use betterlite_http::error::HttpError;
use betterlite_logging::humanloop::settings::SettingsError;
use betterlite_logging::registry::catalog::CatalogError;
use betterlite_prompts::gitlab_templates::error::ManagerError;
use thiserror::Error;

use crate::routing::prompt_affinity::facts::CatalogFactsError;

// why an arm built no manager; init logs it the way LiteLLM's except branch does
#[derive(Debug, Error)]
pub enum ArmError {
    #[error("Gitlab configuration not found. Please set litellm.global_gitlab_config first.")]
    GitLabConfig,
    #[error("BitBucket configuration not found. Please set litellm.global_bitbucket_config first.")]
    BitBucketConfig,
    #[error(transparent)]
    Dotprompt(serde_json::Error),
    #[error(transparent)]
    GitLab(ManagerError),
    #[error("the GitLab prompt manager waited on a fetch while it built")]
    GitLabPending,
    #[error(transparent)]
    HumanloopSettings(SettingsError),
    #[error(transparent)]
    HumanloopTransport(HttpError),
    #[error(transparent)]
    Langfuse(CatalogError),
    #[error(transparent)]
    CacheFacts(CatalogFactsError),
}
