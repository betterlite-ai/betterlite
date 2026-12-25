use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;

use crate::key_events::types::KeyEventCaller;

pub const INTERNAL_JOBS_API_KEY: &str = "litellm_internal_jobs";

// the UserAPIKeyAuth fields delete_verification_tokens and the archive read
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DeleteCaller {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub user_role: Option<UserRole>,
    #[serde(default)]
    pub token: Option<SecretString>,
    #[serde(default)]
    pub api_key: Option<SecretString>,
    #[serde(default)]
    pub metadata: Option<JsonValue>,
    #[serde(default)]
    pub team_metadata: Option<JsonValue>,
}

impl DeleteCaller {
    #[must_use]
    pub fn is_internal_job(&self) -> bool {
        self.api_key
            .as_ref()
            .is_some_and(|api_key| api_key.expose_secret() == INTERNAL_JOBS_API_KEY)
    }

    #[must_use]
    pub fn identity(&self) -> CallerIdentity {
        CallerIdentity {
            user_id: self.user_id.clone(),
            api_key: self.api_key.clone(),
            metadata: self.metadata.clone(),
            team_metadata: self.team_metadata.clone(),
        }
    }

    #[must_use]
    pub fn key_event_caller(&self) -> KeyEventCaller {
        KeyEventCaller {
            identity: self.identity(),
            token: self.token.clone(),
        }
    }
}
