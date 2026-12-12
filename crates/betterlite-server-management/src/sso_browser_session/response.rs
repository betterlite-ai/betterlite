use super::{BrowserSession, Callback, Issued, SessionError};
use crate::password_login::LoginResult;
use crate::password_login::error::LoginError;
use crate::password_login::projection::create_ui_token_object;
use crate::sso_login_entry::response::redirect;
use crate::sso_pkce::OsEntropy;
use crate::sso_return_targets::cookie::session_token_cookie;
use crate::sso_return_targets::login_code::{LoginCodeCache, LoginCodeCaches};
use crate::sso_return_targets::redirect::{ReturnToRedirect, sso_return_to_redirect};
use crate::sso_user_sync::values::SsoUserDefinedValues;
use crate::ui_session_token::encode_ui_session_jwt;
use axum::response::Response;
use betterlite_auth::sso_types::identity::LoginMethod;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_server_base::custom_url::get_custom_url;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use secrecy::SecretString;
use serde::Serialize;

pub(super) struct SessionIdentity {
    pub issued: Issued,
    pub role: String,
    pub email: Option<String>,
}

#[derive(Serialize)]
struct ExperimentalUser<'user> {
    user_id: &'user str,
    user_role: &'user str,
}

impl<E> BrowserSession<'_, E> {
    pub(super) fn sign(
        &self,
        session: SessionIdentity,
        values: &SsoUserDefinedValues,
        now: DateTime<Utc>,
        zones: &TimeZoneDatabase,
    ) -> Result<SecretString, SessionError> {
        let SessionIdentity {
            issued,
            role,
            email,
        } = session;
        let sections = &self.config.sections;
        let key = if sections.password_login.experimental == Some(true) {
            self.mint(values, &role, now)?
        } else {
            issued.token
        };
        let login = LoginResult {
            user_id: issued.user_id,
            key,
            user_role: Some(role),
            user_email: email,
            login_method: LoginMethod::Sso,
            password_reset_required: false,
        };
        let token = create_ui_token_object(&login, sections, true);
        let empty = SecretString::from("");
        let master = self
            .config
            .general_settings
            .master_key
            .as_ref()
            .unwrap_or(&empty);
        Ok(SecretString::from(encode_ui_session_jwt(
            &token,
            master,
            &sections.ui_session_token,
            now,
            zones,
        )?))
    }

    fn mint(
        &self,
        values: &SsoUserDefinedValues,
        role: &str,
        now: DateTime<Utc>,
    ) -> Result<SecretString, LoginError> {
        let identity = ExperimentalUser {
            user_id: &values.user_id,
            user_role: values.user_role.as_deref().unwrap_or(role),
        };
        let mut user: LiteLLMUserTable = serde_json::from_slice(&serde_json::to_vec(&identity)?)?;
        user.max_budget = self.config.sections.password_login.budget;
        self.experimental.mint(&user, now)
    }

    pub(super) async fn redirect<R, U>(
        &self,
        input: &Callback<'_>,
        token: &SecretString,
        caches: LoginCodeCaches<'_, R, U>,
    ) -> Result<Response, SessionError>
    where
        E: Sync,
        R: LoginCodeCache,
        U: LoginCodeCache,
    {
        let target = ReturnToRedirect {
            now_unix: input.now.timestamp(),
            return_to: input.return_to,
            jwt_token: token,
            control_plane_url: input.control_plane_url,
            secure: input.secure,
            caches,
            entropy: &OsEntropy,
        };
        if let Some(response) = sso_return_to_redirect(&target).await? {
            return Ok(response);
        }
        let mut dashboard = get_custom_url(
            self.config
                .sections
                .sso_status_debug
                .proxy_base_url
                .as_deref(),
            input.base_url,
            input.root_path,
            Some("ui/"),
        );
        dashboard.push_str("?login=success");
        let cookie = session_token_cookie(token, input.secure)?;
        Ok(redirect(&dashboard, &[cookie]))
    }
}
