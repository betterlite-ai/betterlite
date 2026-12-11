pub mod admin;
pub mod credentials;
pub mod error;
pub mod experimental;
#[cfg(any(test, feature = "testing"))]
pub mod fixtures;
pub mod maintenance;
pub mod ports;
pub mod postgres;
pub mod projection;
mod tests;

use self::admin::{AdminRequest, AdminUpdate};
use self::credentials::matches_credentials;
use self::error::{LoginError, rejection};
use self::experimental::ExperimentalIssuer;
use self::maintenance::Maintenance;
use self::ports::{LoginRows, PasswordMetadata, SessionIssuer, SessionRequest};
use self::projection::create_ui_token_object;
use crate::env_credential_login::is_enabled;
use crate::login_throttle::attempt::{Attempt, LoginAttempt};
use crate::login_throttle::throttle::LoginThrottle;
use crate::ui_session_token::encode_ui_session_jwt;
use crate::user_bulk_create::key::KeyOperation;
use async_trait::async_trait;
use betterlite_auth::sso_types::identity::LoginMethod;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::Sections;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::proxy_enums::special_proxy_strings::{LITELLM_PROXY_ADMIN_NAME, UI_TEAM_ID};
use betterlite_server_base::key_fields::values::ExposedSecret;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Serialize)]
pub struct LoginResult {
    pub user_id: String,
    #[serde(
        serialize_with = "serde_with::As::<serde_with::FromIntoRef<ExposedSecret>>::serialize"
    )]
    pub key: SecretString,
    pub user_email: Option<String>,
    pub user_role: Option<String>,
    pub login_method: LoginMethod,
    pub password_reset_required: bool,
}

pub struct PasswordLogin<'service> {
    pub sections: &'service Sections,
    pub master_key: Option<&'service SecretString>,
    pub sso_ready: bool,
    pub rows: Option<&'service dyn LoginRows>,
    pub admin: AdminUpdate<'service>,
    pub maintenance: Maintenance<'service>,
    pub keys: &'service dyn SessionIssuer,
    pub experimental: &'service dyn ExperimentalIssuer,
    pub timezone: &'service TimeZoneDatabase,
}

#[async_trait]
pub trait PasswordAuthenticator: Send + Sync {
    async fn authenticate(
        &self,
        username: &str,
        password: &SecretString,
        throttle: &LoginThrottle,
    ) -> Result<LoginResult, LoginError>;
    fn encode_session(
        &self,
        result: &LoginResult,
        premium_user: bool,
    ) -> Result<SecretString, LoginError>;
}

#[async_trait]
impl PasswordAuthenticator for PasswordLogin<'_> {
    async fn authenticate(
        &self,
        username: &str,
        password: &SecretString,
        throttle: &LoginThrottle,
    ) -> Result<LoginResult, LoginError> {
        if self.sections.env_credential_login.sso_blocks_password_login && self.sso_ready {
            return Err(LoginError::from(rejection(
                403,
                "disable_password_login_when_sso_enabled",
                "Use the configured SSO provider to sign in.",
            )));
        }
        let master = self.master_key.ok_or_else(|| {
            rejection(500, "master_key", "A master key is required for UI login.")
        })?;
        let attempt = match throttle.attempt(username).await? {
            Attempt::Allowed(attempt) => attempt,
            Attempt::Refused(refused) => return Err(LoginError::from(refused.exception())),
        };
        let admin_match = !self.sections.env_credential_login.env_login_disabled
            && matches_credentials(
                &self.sections.password_login,
                Some(master),
                username,
                password,
            )?;
        self.sign_in(username, password, admin_match, attempt).await
    }

    fn encode_session(
        &self,
        result: &LoginResult,
        premium_user: bool,
    ) -> Result<SecretString, LoginError> {
        let master = self.master_key.ok_or_else(|| {
            rejection(500, "master_key", "A master key is required for UI login.")
        })?;
        let token = create_ui_token_object(result, self.sections, premium_user);
        let signed = encode_ui_session_jwt(
            &token,
            master,
            &self.sections.ui_session_token,
            (self.maintenance.clock)(),
            self.timezone,
        )?;
        Ok(SecretString::from(signed))
    }
}

impl PasswordLogin<'_> {
    async fn sign_in(
        &self,
        username: &str,
        password: &SecretString,
        admin_match: bool,
        attempt: LoginAttempt<'_>,
    ) -> Result<LoginResult, LoginError> {
        let found = match self.rows {
            Some(rows) => rows.find_email(username).await?,
            None => None,
        };
        let result = if admin_match {
            LoginResult {
                user_id: LITELLM_PROXY_ADMIN_NAME.to_owned(),
                key: self.admin_key(found.as_ref()).await?,
                user_email: None,
                user_role: Some("proxy_admin".to_owned()),
                login_method: LoginMethod::UsernamePassword,
                password_reset_required: false,
            }
        } else if let Some(user) = found {
            let Some(result) = self.user_login(&user, password).await? else {
                attempt.failed().await?;
                return Err(self.invalid_credentials());
            };
            result
        } else {
            attempt.failed().await?;
            return Err(self.invalid_credentials());
        };
        attempt.succeeded().await?;
        Ok(result)
    }

    fn invalid_credentials(&self) -> LoginError {
        let message = if is_enabled(&self.sections.env_credential_login, self.sso_ready) {
            "Invalid credentials. Check UI_USERNAME and UI_PASSWORD, or your user password."
        } else {
            "Invalid credentials. Check your user password."
        };
        LoginError::from(rejection(401, "invalid_credentials", message))
    }

    async fn admin_key(&self, user: Option<&LiteLLMUserTable>) -> Result<SecretString, LoginError> {
        let settings = &self.sections.password_login;
        self.admin.update(&settings.admin_id).await?;
        let key = self
            .session(&settings.admin_id, Some("proxy_admin"), None)
            .await?;
        if settings.experimental != Some(true) {
            return Ok(key);
        }
        let identity = AdminRequest {
            user_id: LITELLM_PROXY_ADMIN_NAME,
            user_role: UserRole::ProxyAdmin,
        };
        let mut synthetic: LiteLLMUserTable =
            serde_json::from_str(&serde_json::to_string(&identity)?)?;
        synthetic.max_budget = settings.budget;
        self.experimental
            .mint(user.unwrap_or(&synthetic), (self.maintenance.clock)())
    }

    async fn user_login(
        &self,
        user: &LiteLLMUserTable,
        password: &SecretString,
    ) -> Result<Option<LoginResult>, LoginError> {
        let stored = user
            .password
            .as_ref()
            .ok_or_else(|| rejection(401, "password", "This user has no password set."))?;
        if !self
            .maintenance
            .hashing
            .verify_password(password, stored.expose_secret())
            .await
        {
            return Ok(None);
        }
        let breached = match self.rows {
            Some(rows) => self.maintenance.update(user, password, rows).await?,
            None => false,
        };
        let reset = breached || user.password_reset_required.is_some_and(|flag| flag.0);
        let key = self
            .session(&user.user_id, user.user_role.as_deref(), Some(reset))
            .await?;
        Ok(Some(LoginResult {
            user_id: user.user_id.clone(),
            key,
            user_email: user.user_email.clone(),
            user_role: user.user_role.clone(),
            login_method: LoginMethod::UsernamePassword,
            password_reset_required: reset,
        }))
    }

    async fn session(
        &self,
        user_id: &str,
        role: Option<&str>,
        reset: Option<bool>,
    ) -> Result<SecretString, LoginError> {
        if !self.sections.password_login.database_configured {
            return Err(LoginError::from(rejection(
                500,
                "DATABASE_URL",
                "Configure a database to create UI sessions.",
            )));
        }
        let request = SessionRequest {
            request_type: KeyOperation::Key,
            llm_router: None,
            models: Vec::new(),
            aliases: BTreeMap::new(),
            config: BTreeMap::new(),
            user_id: user_id.to_owned(),
            user_role: role.map(str::to_owned),
            duration: self.sections.ui_session_token.duration.clone(),
            key_max_budget: self.sections.password_login.budget,
            team_id: UI_TEAM_ID,
            spend: Decimal::ZERO,
            metadata: reset.map(|required| PasswordMetadata {
                login_method: LoginMethod::UsernamePassword,
                password_reset_required: required.then_some(true),
            }),
            allowed_routes: (reset == Some(true))
                .then(|| vec!["/user/password/change", "/session/logout"]),
        };
        self.keys.create(&request).await
    }
}
