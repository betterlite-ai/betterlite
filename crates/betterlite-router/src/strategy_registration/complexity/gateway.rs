use std::io;
use std::sync::Arc;
use std::sync::mpsc::RecvTimeoutError;

use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use secrecy::SecretString;
use thiserror::Error;
use tokio::time::error::Elapsed;

use super::ComplexityDeclaration;
use crate::classifier_context::images::VisionSettings;
use crate::complexity_config::Resolved;
use crate::complexity_scoring::config::Config as ScoringConfig;
use crate::jev_classifier::service::JevClassifierService;
use crate::llm_classifier::settings::SettingsInputs;
use crate::strategy_registration::error::RegistrationError;
use crate::two_solver_classifier::service::TwoSolverService;

#[derive(Clone, Debug, Default)]
pub struct TypesafeSecrets {
    pub api_key: Option<SecretString>,
    pub api_base: Option<SecretString>,
}

// what ComplexityRouter.__init__ resolved for one deployment before the gateway builds its classifier client
pub struct GatewayInputs<'input> {
    pub declared: &'input ComplexityDeclaration,
    pub llm: SettingsInputs<'input>,
    pub resolved: &'input Resolved,
    pub scoring: ScoringConfig,
    pub clock: Arc<dyn Fn() -> f64 + Send + Sync>,
}

// the llm_v2 classifier with the model and vision settings the pipeline reads beside the service
pub struct SolverClassifier {
    pub service: TwoSolverService,
    pub model: String,
    pub vision: VisionSettings,
}

// the llm_v2 and jev classifiers, whose completion, secrets, transport and response log only the gateway holds
pub trait GatewayClassifiers: Send + Sync {
    fn llm_v2(&self, inputs: GatewayInputs<'_>) -> Result<SolverClassifier, RegistrationError>;
    fn jev(&self, inputs: GatewayInputs<'_>) -> Result<JevClassifierService, RegistrationError>;
}

#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("the server state is gone")]
    StateGone,
    #[error("jev_classifier_config is required when classifier_type is 'jev'")]
    MissingJevConfig,
    #[error("{name} could not be read: {source}")]
    Secret {
        name: &'static str,
        #[source]
        source: SecretLookupError,
    },
    #[error("{name} was not read within the secret wait: {source}")]
    SecretWait {
        name: &'static str,
        #[source]
        source: Elapsed,
    },
    #[error("{name} was not read within the secret wait")]
    SecretExpired { name: &'static str },
    #[error("{name} was not read within the secret wait: {source}")]
    SecretReceive {
        name: &'static str,
        #[source]
        source: RecvTimeoutError,
    },
    #[error("{name} could not be read: the secret lookup runtime did not start: {source}")]
    SecretRuntime {
        name: &'static str,
        #[source]
        source: io::Error,
    },
}
