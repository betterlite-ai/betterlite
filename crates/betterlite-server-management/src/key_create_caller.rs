use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, is_team_service_account};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::Deserialize;

use crate::key_delegation::caller::Caller;
use crate::key_events::types::KeyEventCaller;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::team_access::caller::TeamCaller;

// The UserAPIKeyAuth fields _common_key_generation_helper reads, taken once from the key's serde form.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CreateCaller {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub user_role: Option<UserRole>,
    #[serde(default)]
    pub team_id: Option<String>,
    #[serde(default)]
    pub is_session_token: bool,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    pub max_budget: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    pub user_max_budget: Option<Decimal>,
    #[serde(default)]
    pub token: Option<SecretString>,
    #[serde(default)]
    pub api_key: Option<SecretString>,
    #[serde(default)]
    pub metadata: Option<JsonValue>,
    #[serde(default)]
    pub team_metadata: Option<JsonValue>,
    #[serde(skip)]
    pub team_service_account: bool,
}

impl CreateCaller {
    pub fn from_auth(auth: &UserAPIKeyAuth) -> Result<Self, serde_json::Error> {
        let mut caller: Self = serde_json::from_value(serde_json::to_value(auth)?)?;
        caller.team_service_account = is_team_service_account(auth);
        Ok(caller)
    }

    // LiteLLM compares the role text, so only PROXY_ADMIN passes; a proxy admin viewer does not
    #[must_use]
    pub const fn is_proxy_admin(&self) -> bool {
        matches!(
            self.user_role,
            // LiteLLM's own role text comparison
            Some(UserRole::ProxyAdmin)
        )
    }

    #[must_use]
    pub fn is_ui_session_token(&self) -> bool {
        self.team_id
            .as_deref()
            // the dashboard team id is the one caller team that exempts a UI session key
            .is_some_and(|team| team == UI_TEAM_ID)
    }

    #[must_use]
    pub fn team_caller(&self) -> TeamCaller {
        TeamCaller {
            user_id: self.user_id.clone(),
            user_role: self.user_role,
            team_id: self.team_id.clone(),
            team_service_account: self.team_service_account,
        }
    }

    #[must_use]
    pub const fn delegation_caller(&self, ui_session_team_key: bool) -> Caller {
        Caller {
            role: self.user_role,
            is_session_token: self.is_session_token,
            is_ui_session_team_key: ui_session_team_key,
        }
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
