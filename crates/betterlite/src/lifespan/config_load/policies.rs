use std::sync::{Arc, Mutex};

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;

use super::error::ConfigLoadError;
use super::values::json_object;
use crate::config_boot::error::ConfigBootError;
use crate::config_boot::policy::{PolicyEngine, init_policy_engine};
use crate::job_scheduler::BoxFuture;

pub struct RefusingPolicyEngine;

#[derive(Debug, thiserror::Error)]
#[error("no policy engine is installed for 'policies'")]
struct MissingPolicyEngine;

impl PolicyEngine for RefusingPolicyEngine {
    fn init_policies<'config>(
        &'config self,
        _policies: &'config JsonValue,
        _policy_attachments: Option<&'config JsonValue>,
        _validate_db: bool,
    ) -> BoxFuture<'config, Result<(), ConfigBootError>> {
        Box::pin(async {
            Err(ConfigBootError::Step {
                step: "initializing the policy engine",
                source: Box::new(MissingPolicyEngine),
            })
        })
    }
}

pub struct InitializedPolicies {
    pub registry: Arc<Mutex<PolicyRegistry>>,
    pub attachments: Arc<Mutex<AttachmentRegistry>>,
}

pub async fn init_policies(config: &Config) -> Result<InitializedPolicies, ConfigLoadError> {
    let raw = json_object(&config.document.values);
    init_policy_engine(Some(&raw), false, &RefusingPolicyEngine)
        .await
        .map_err(|source| ConfigLoadError::MissingPolicyEngine {
            source: Box::new(source),
        })?;
    Ok(InitializedPolicies {
        registry: Arc::new(Mutex::new(PolicyRegistry::default())),
        attachments: Arc::new(Mutex::new(AttachmentRegistry::default())),
    })
}
