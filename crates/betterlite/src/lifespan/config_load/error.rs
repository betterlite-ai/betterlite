use std::io;

use betterlite_bedrock::credentials::chain::ChainError;
use betterlite_logging::worker::WorkerError;
use betterlite_prompts::startup_init::error::InitPromptsError;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_server::app::callbacks::audit_startup::AuditStartupError;
use betterlite_server_passthrough::pass_through_credentials::CredentialError;
use thiserror::Error;

use crate::config_boot::error::ConfigBootError;
use crate::config_boot::raw_secret_manager::RawSecretManagerError;

#[derive(Debug, Error)]
pub enum ConfigLoadError {
    #[error(transparent)]
    SecretsManager(#[from] Box<RawSecretManagerError>),
    #[error(transparent)]
    ConfigBoot(#[from] Box<ConfigBootError>),
    #[error("could not start the config load environment thread: {source}")]
    EnvironmentThread {
        #[source]
        source: io::Error,
    },
    #[error("the config load environment was canceled")]
    EnvironmentCanceled,
    #[error(transparent)]
    AwsCredentials(#[from] Box<ChainError>),
    #[error(transparent)]
    SecretLookup(#[from] Box<SecretLookupError>),
    #[error("the audit worker could not start: {source}")]
    AuditWorker {
        #[source]
        source: WorkerError,
    },
    #[error(transparent)]
    AuditStartup(#[from] Box<AuditStartupError>),
    #[error(transparent)]
    Prompts(#[from] Box<InitPromptsError>),
    #[error(transparent)]
    VertexDefault(#[from] Box<CredentialError>),
    #[error("no policy engine is installed for 'policies'")]
    MissingPolicyEngine {
        #[source]
        source: Box<ConfigBootError>,
    },
}
