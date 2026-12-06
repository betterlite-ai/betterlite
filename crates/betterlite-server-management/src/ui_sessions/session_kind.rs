use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;

use super::error::UiSessionError;

// B788 owns the password-login metadata record; this module reads only its declared login_method value.
pub const PASSWORD_LOGIN_METHOD: &str = "username_password";
const LOGIN_METHOD_FIELD: &str = "login_method";

// The UserAPIKeyAuth fields the two endpoints read, taken once from the key's serde form.
#[derive(Debug, Deserialize)]
pub struct CallerFields {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub team_id: Option<String>,
    #[serde(default)]
    pub token: Option<SecretString>,
    #[serde(default)]
    pub api_key: Option<SecretString>,
    #[serde(default)]
    pub metadata: Option<JsonValue>,
    #[serde(default)]
    pub team_metadata: Option<JsonValue>,
}

impl CallerFields {
    pub fn from_auth(auth: &UserAPIKeyAuth) -> Result<Self, UiSessionError> {
        let value = serde_json::to_value(auth).map_err(UiSessionError::Caller)?;
        let fields: Self = serde_json::from_value(value).map_err(UiSessionError::Caller)?;
        Ok(fields)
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
    pub fn is_ui_session(&self) -> bool {
        self.team_id.as_deref() == Some(UI_TEAM_ID)
    }

    // _is_password_login_session: the team first, then the dict validator, which fails into the outer 500.
    pub fn is_password_login_session(&self) -> Result<bool, UiSessionError> {
        if !self.is_ui_session() {
            return Ok(false);
        }
        let Some(JsonValue::Object(fields)) = &self.metadata else {
            return Err(UiSessionError::InvalidMetadata);
        };
        Ok(matches!(
            fields.get(LOGIN_METHOD_FIELD),
            Some(JsonValue::String(method)) if method == PASSWORD_LOGIN_METHOD
        ))
    }

    #[must_use]
    pub fn hashed_token(&self) -> Option<String> {
        self.token
            .as_ref()
            .map(|token| token.expose_secret().to_owned())
    }
}
