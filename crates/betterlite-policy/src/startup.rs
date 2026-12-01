pub mod printer;

mod tests;

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use indexmap::IndexMap;
use thiserror::Error;

use crate::attachment::AttachmentRegistry;
use crate::pipeline::json_value::JsonValue;
use crate::registry::{PolicyRegistry, RawPolicy, RegistryError};
use crate::validation::PolicyValidator;
use crate::validation::error::PolicyParseError;
use crate::validation::lookup::{GuardrailRegistry, NoRouter};
use crate::validation::types::{PolicyValidationErrorType, PolicyValidationResponse};
use crate::values::PolicyAttachment;

// LiteLLM's init_policies arguments that are plain switches, kept together because a function takes at most one bool
#[derive(Debug, Clone, Copy)]
pub struct PolicyInitOptions {
    pub validate_db: bool,
    pub fail_on_error: bool,
}

#[derive(Debug)]
pub struct PolicyStartup<Guardrails, Database> {
    pub policies: Arc<Mutex<PolicyRegistry>>,
    pub attachments: Arc<Mutex<AttachmentRegistry>>,
    pub validator: PolicyValidator<Guardrails, Database, NoRouter>,
}

#[derive(Debug, Error)]
pub enum PolicyStartupError {
    #[error("Policy validation failed with {count} error(s):\n{details}")]
    ValidationFailed { count: usize, details: String },
    #[error("Failed to load policies: {source}")]
    LoadPolicies {
        #[source]
        source: PolicyLoadError,
    },
    #[error("Failed to load policy attachments: {source}")]
    LoadAttachments {
        #[source]
        source: serde_json::Error,
    },
    #[error("Failed to print policies on startup: {source}")]
    Print {
        #[source]
        source: io::Error,
    },
}

#[derive(Debug, Error)]
pub enum PolicyLoadError {
    #[error(transparent)]
    Parse(#[from] PolicyParseError),
    #[error(transparent)]
    Registry(#[from] RegistryError),
}

impl<Guardrails, Database> PolicyStartup<Guardrails, Database>
where
    Guardrails: GuardrailRegistry,
{
    #[must_use]
    pub const fn new(
        policies: Arc<Mutex<PolicyRegistry>>,
        attachments: Arc<Mutex<AttachmentRegistry>>,
        validator: PolicyValidator<Guardrails, Database, NoRouter>,
    ) -> Self {
        Self {
            policies,
            attachments,
            validator,
        }
    }

    // init_policies: validate first, stop on errors when fail_on_error, then load policies and attachments
    pub fn init_policies(
        &self,
        policies_config: &IndexMap<String, JsonValue>,
        policy_attachments_config: Option<&[JsonValue]>,
        options: PolicyInitOptions,
    ) -> Result<PolicyValidationResponse, PolicyStartupError> {
        tracing::info!("Initializing {} policies...", policies_config.len());
        if let Err(source) = printer::print_policies_on_startup(
            &mut io::stdout(),
            policies_config,
            policy_attachments_config,
        ) {
            return Err(PolicyStartupError::Print { source });
        }
        let validation = validate_and_log(&self.validator, policies_config, options)?;
        load_policies(&self.policies, policies_config)?;
        load_attachments(&self.attachments, policy_attachments_config)?;
        Ok(validation)
    }
}

fn validate_and_log<Guardrails, Database>(
    validator: &PolicyValidator<Guardrails, Database, NoRouter>,
    policies_config: &IndexMap<String, JsonValue>,
    options: PolicyInitOptions,
) -> Result<PolicyValidationResponse, PolicyStartupError>
where
    Guardrails: GuardrailRegistry,
{
    let validation = validator.validate_policy_config(policies_config, options.validate_db);
    log_validation(&validation);
    if !validation.valid && options.fail_on_error {
        let details = validation
            .errors
            .iter()
            .map(|error| format!("[{}] {}", error.policy_name, error.message))
            .collect::<Vec<String>>()
            .join("\n");
        return Err(PolicyStartupError::ValidationFailed {
            count: validation.errors.len(),
            details,
        });
    }
    Ok(validation)
}

fn log_validation(validation: &PolicyValidationResponse) {
    for error in &validation.errors {
        tracing::error!(
            "Policy validation error in '{}': [{}] {}",
            error.policy_name,
            error_type_name(error.error_type),
            error.message
        );
    }
    for warning in &validation.warnings {
        tracing::warn!(
            "Policy validation warning in '{}': [{}] {}",
            warning.policy_name,
            error_type_name(warning.error_type),
            warning.message
        );
    }
}

// load_policies: the registry parses the raw entries, and a failure leaves the registry untouched
fn load_policies(
    registry: &Mutex<PolicyRegistry>,
    policies_config: &IndexMap<String, JsonValue>,
) -> Result<(), PolicyStartupError> {
    let outcome = raw_policies(policies_config)
        .map_err(PolicyLoadError::from)
        .and_then(|policies| {
            registry
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .load_policies(policies)
                .map_err(PolicyLoadError::from)
        });
    match outcome {
        Ok(()) => {
            tracing::info!("Successfully loaded {} policies", policies_config.len());
            Ok(())
        }
        Err(source) => {
            tracing::error!("Failed to load policies: {source}");
            Err(PolicyStartupError::LoadPolicies { source })
        }
    }
}

// load_attachments: only a present, non-empty list is loaded, as in LiteLLM's `if policy_attachments_config:`
fn load_attachments(
    registry: &Mutex<AttachmentRegistry>,
    policy_attachments_config: Option<&[JsonValue]>,
) -> Result<(), PolicyStartupError> {
    let Some(values) = policy_attachments_config.filter(|values| !values.is_empty()) else {
        return Ok(());
    };
    let attachments = raw_attachments(values).map_err(|source| {
        tracing::error!("Failed to load policy attachments: {source}");
        PolicyStartupError::LoadAttachments { source }
    })?;
    let loaded = attachments.len();
    registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .load_attachments(attachments);
    tracing::info!("Successfully loaded {loaded} policy attachments");
    Ok(())
}

fn raw_policies(
    policies_config: &IndexMap<String, JsonValue>,
) -> Result<BTreeMap<String, RawPolicy>, PolicyParseError> {
    let mut raw = BTreeMap::new();
    for (policy_name, value) in policies_config {
        let text = serde_json::to_string(value)?;
        let policy: RawPolicy = serde_json::from_str(&text)?;
        raw.insert(policy_name.clone(), policy);
    }
    Ok(raw)
}

fn raw_attachments(values: &[JsonValue]) -> Result<Vec<PolicyAttachment>, serde_json::Error> {
    let mut attachments = Vec::new();
    for value in values {
        let text = serde_json::to_string(value)?;
        attachments.push(serde_json::from_str::<PolicyAttachment>(&text)?);
    }
    Ok(attachments)
}

const fn error_type_name(error_type: PolicyValidationErrorType) -> &'static str {
    match error_type {
        PolicyValidationErrorType::InvalidGuardrail => "invalid_guardrail",
        PolicyValidationErrorType::InvalidTeam => "invalid_team",
        PolicyValidationErrorType::InvalidKey => "invalid_key",
        PolicyValidationErrorType::InvalidModel => "invalid_model",
        PolicyValidationErrorType::InvalidInheritance => "invalid_inheritance",
        PolicyValidationErrorType::CircularInheritance => "circular_inheritance",
        PolicyValidationErrorType::InvalidScope => "invalid_scope",
        PolicyValidationErrorType::InvalidSyntax => "invalid_syntax",
    }
}
