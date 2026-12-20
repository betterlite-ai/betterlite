pub mod config;
pub mod persistence;
pub mod validator;

mod tests;

use std::sync::{Arc, Mutex};

use betterlite_config::sections::policy_engine::Settings;
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_guardrails::guardrail_registry::rows::GuardrailRows;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::startup::{PolicyInitOptions, PolicyStartup, PolicyStartupError};
use betterlite_policy::validation::PolicyValidator;
use betterlite_policy::validation::lookup::NoRouter;
use betterlite_policy::validation::types::PolicyValidationResponse;
use thiserror::Error;

use self::config::PolicyInputs;
use self::persistence::{Database, Persistence, PolicyStorage};
use self::validator::{LiveGuardrails, StartupGuardrails};
use crate::policy_inspect_routes::PolicySync;

#[derive(Debug, Error)]
pub enum PolicyRuntimeError {
    #[error("the policy settings do not convert to startup inputs: {source}")]
    Inputs {
        #[source]
        source: serde_json::Error,
    },
    #[error(transparent)]
    Startup { source: PolicyStartupError },
}

pub struct PolicyRuntime<Rows: GuardrailRows = DatabaseGuardrailRows, Client = Database> {
    pub policies: Arc<Mutex<PolicyRegistry>>,
    pub attachments: Arc<Mutex<AttachmentRegistry>>,
    pub validator: PolicyValidator<LiveGuardrails<Rows>, Arc<Client>, NoRouter>,
    pub persistence: Option<Arc<dyn PolicySync>>,
}

impl<Rows: GuardrailRows, Client: PolicyStorage + 'static> PolicyRuntime<Rows, Client> {
    #[must_use]
    pub fn new(guardrails: Arc<GuardrailRuntime<Rows>>, database: Option<Arc<Client>>) -> Self {
        let policies = Arc::default();
        let attachments = Arc::default();
        let persistence = database.as_ref().map(|client| -> Arc<dyn PolicySync> {
            Arc::new(Persistence {
                database: Arc::clone(client),
                policies: Arc::clone(&policies),
                attachments: Arc::clone(&attachments),
            })
        });
        Self {
            policies,
            attachments,
            validator: PolicyValidator {
                guardrails: LiveGuardrails {
                    runtime: guardrails,
                },
                database,
                router: None,
            },
            persistence,
        }
    }

    // Wait for guardrail writers before entering the synchronous validator. A second try_read can lose to a queued writer.
    pub async fn startup(&self) -> PolicyStartup<StartupGuardrails<'_>, Arc<Client>> {
        let handler = self.validator.guardrails.runtime.handler().read().await;
        let validator = PolicyValidator {
            guardrails: StartupGuardrails(handler),
            database: self.validator.database.as_ref().map(Arc::clone),
            router: None,
        };
        PolicyStartup::new(
            Arc::clone(&self.policies),
            Arc::clone(&self.attachments),
            validator,
        )
    }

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
        self.startup()
            .await
            .init_policies(&inputs.policies, Some(&inputs.attachments), options)
            .map_err(|source| PolicyRuntimeError::Startup { source })
    }
}
