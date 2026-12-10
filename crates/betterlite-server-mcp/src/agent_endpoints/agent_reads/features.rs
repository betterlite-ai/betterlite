use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::management_rbac::Settings as FeatureSettings;
use betterlite_server_base::caller_identity::caller_identity;
use betterlite_server_base::management_rbac::guard::{AdminPrivileges, check_feature_access};
use betterlite_server_base::management_rbac::{FeatureAccessError, FeatureName};
use thiserror::Error;

// check_feature_access_for_user's answers: the 403 body B864 names, and the failures around it.
#[derive(Debug, Error)]
pub enum AgentFeatureError {
    #[error("{}", .0.denial().error)]
    Denied(Box<FeatureName>),
    #[error("the admin privilege check failed")]
    Privileges,
    #[error("the caller identity could not be read")]
    Identity(#[source] serde_json::Error),
}

#[async_trait]
pub trait AgentFeatureGate: Send + Sync {
    async fn check(&self, principal: &Principal) -> Result<(), AgentFeatureError>;
}

// B864's guard over the same user and team reads the other management routes use.
pub struct StoreAgentFeatureGate {
    pub settings: FeatureSettings,
    pub privileges: Arc<dyn AdminPrivileges<Failure = Infallible>>,
}

#[async_trait]
impl AgentFeatureGate for StoreAgentFeatureGate {
    async fn check(&self, principal: &Principal) -> Result<(), AgentFeatureError> {
        let identity = caller_identity(principal).map_err(AgentFeatureError::Identity)?;
        let role = identity
            .user_role
            .as_deref()
            .and_then(|text| text.parse::<UserRole>().ok());
        let outcome = check_feature_access(
            role,
            identity.user_id.as_deref(),
            FeatureName::Agents,
            &self.settings,
            self.privileges.as_ref(),
        )
        .await;
        match outcome {
            Ok(()) => Ok(()),
            Err(error) => Err(match error {
                FeatureAccessError::Disabled(feature) => {
                    AgentFeatureError::Denied(Box::new(feature))
                }
                FeatureAccessError::Privileges(never) => match never {},
            }),
        }
    }
}
