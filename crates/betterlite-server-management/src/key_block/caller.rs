use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use secrecy::SecretString;
use serde::Deserialize;

// the UserAPIKeyAuth fields the block check and its audit read
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BlockCaller {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub user_role: Option<UserRole>,
    #[serde(default)]
    pub api_key: Option<SecretString>,
    #[serde(default)]
    pub metadata: Option<JsonValue>,
    #[serde(default)]
    pub team_metadata: Option<JsonValue>,
}

impl BlockCaller {
    #[must_use]
    pub fn is_proxy_admin(&self) -> bool {
        self.user_role == Some(UserRole::ProxyAdmin)
    }

    // get_audit_log_changed_by reads the caller's identity and its opt-in metadata
    #[must_use]
    pub fn identity(&self) -> CallerIdentity {
        CallerIdentity {
            user_id: self.user_id.clone(),
            api_key: self.api_key.clone(),
            metadata: self.metadata.clone(),
            team_metadata: self.team_metadata.clone(),
        }
    }

    // Python writes None when the auth object carries no role
    #[must_use]
    pub fn user_role_text(&self) -> String {
        match &self.user_role {
            Some(role) => role.to_string(),
            None => String::from("None"),
        }
    }

    #[must_use]
    pub fn user_id_text(&self) -> String {
        match &self.user_id {
            Some(user_id) => user_id.clone(),
            None => String::from("None"),
        }
    }
}
