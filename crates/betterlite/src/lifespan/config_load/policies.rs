use std::sync::Arc;

use betterlite_config::sections::policy_engine::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_server_ops::policy_runtime::PolicyRuntime;
use betterlite_server_ops::policy_runtime::persistence::Database;

use super::error::ConfigLoadError;
use super::values::json_object;
use crate::config_boot::error::ConfigBootError;
use crate::config_boot::policy::{PolicyEngine, init_policy_engine};
use crate::job_scheduler::BoxFuture;

// the port carries the document's raw values for the skip; the runtime loads the typed section read from the same file
struct RuntimePolicyEngine<'runtime> {
    runtime: &'runtime PolicyRuntime,
    settings: &'runtime Settings,
}

impl PolicyEngine for RuntimePolicyEngine<'_> {
    fn init_policies<'config>(
        &'config self,
        _policies: &'config JsonValue,
        _policy_attachments: Option<&'config JsonValue>,
        _validate_db: bool,
    ) -> BoxFuture<'config, Result<(), ConfigBootError>> {
        Box::pin(async move {
            self.runtime
                .init_policies(self.settings)
                .await
                .map(drop)
                .map_err(|source| ConfigBootError::Step {
                    step: "initializing the policy engine",
                    source: Box::new(source),
                })
        })
    }
}

// runs after init_guardrails_v2, so validation reads the guardrails the config just loaded
pub async fn init_policies(
    config: &Config,
    guardrails: Arc<GuardrailRuntime<DatabaseGuardrailRows>>,
    database: Option<Arc<Database>>,
) -> Result<PolicyRuntime, ConfigLoadError> {
    let runtime = PolicyRuntime::new(guardrails, database);
    let raw = json_object(&config.document.values);
    let engine = RuntimePolicyEngine {
        runtime: &runtime,
        settings: &config.sections.policy_engine,
    };
    init_policy_engine(Some(&raw), runtime.persistence.is_some(), &engine)
        .await
        .map_err(|source| ConfigLoadError::Policies {
            source: Box::new(source),
        })?;
    Ok(runtime)
}
