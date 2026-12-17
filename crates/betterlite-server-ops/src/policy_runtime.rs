pub mod config;
pub mod error;
pub mod validator;

mod tests;

use std::sync::Arc;

use betterlite_config::sections::policy_engine::Settings;
use betterlite_guardrails::guardrail_registry::rows::GuardrailRows;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_policy::startup::{PolicyInitOptions, PolicyStartup};
use betterlite_policy::validation::PolicyValidator;
use betterlite_policy::validation::lookup::NoDatabase;
use betterlite_policy::validation::types::PolicyValidationResponse;

use self::config::PolicyInputs;
use self::error::PolicyRuntimeError;
use self::validator::LiveGuardrails;

// one pair of registries for startup, the database refresh and every request reader; persistence is None without a database
pub struct PolicyRuntime<Rows: GuardrailRows, Client> {
    pub startup: PolicyStartup<LiveGuardrails<Rows>, NoDatabase>,
    pub persistence: Option<Arc<Client>>,
}

impl<Rows: GuardrailRows, Client> PolicyRuntime<Rows, Client> {
    // _init_policy_engine builds PolicyValidator without the router, so no model check runs at startup
    #[must_use]
    pub fn new(guardrails: Arc<GuardrailRuntime<Rows>>, persistence: Option<Arc<Client>>) -> Self {
        let validator = PolicyValidator {
            guardrails: LiveGuardrails {
                runtime: guardrails,
            },
            database: None,
            router: None,
        };
        Self {
            startup: PolicyStartup::new(Arc::default(), Arc::default(), validator),
            persistence,
        }
    }

    // _init_policy_engine passes validate_db=prisma_client is not None and fail_on_error=True
    pub async fn init_policies(
        &self,
        settings: &Settings,
    ) -> Result<PolicyValidationResponse, PolicyRuntimeError> {
        let inputs = PolicyInputs::try_from(settings)
            .map_err(|source| PolicyRuntimeError::Inputs { source })?;
        let options = PolicyInitOptions {
            validate_db: self.persistence.is_some(),
            fail_on_error: true,
        };
        // the validator reads the handler without waiting, so startup holds a read guard while it validates
        let _guardrails = self
            .startup
            .validator
            .guardrails
            .runtime
            .handler()
            .read()
            .await;
        self.startup
            .init_policies(&inputs.policies, Some(&inputs.attachments), options)
            .map_err(|source| PolicyRuntimeError::Startup { source })
    }
}
