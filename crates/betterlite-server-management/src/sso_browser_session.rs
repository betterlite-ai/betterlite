pub mod custom;
pub mod policy;
mod response;
mod tests;

use self::custom::{CustomSso, HookError};
use self::policy::{ProviderResult, extract, verify_group};
use self::response::SessionIdentity;
use crate::password_login::error::{LoginError, rejection};
use crate::password_login::experimental::ExperimentalIssuer;
use crate::sso_identity_bridge::enrollment::{InteractiveEnroller, enroll_microsoft_subject};
// ast-grep-ignore: no-long-names - B1617 exposes the LiteLLM diagnostic by its original name.
use crate::sso_identity_bridge::warnings::warn_if_id_jag_assertion_uncaptured as warn_uncaptured;
use crate::sso_return_targets::SsoReturnTargetError;
use crate::sso_return_targets::login_code::{LoginCodeCache, LoginCodeCaches};
use crate::sso_user_sync::identity::SsoUserIdentity;
use crate::sso_user_sync::service::{SsoJwtError, SsoSync};
use crate::sso_user_sync::values::{
    INTERNAL_USER_VIEWER_ROLE, SsoUserDefinedValues, apply_user_info_values,
};
use crate::ui_session_token::UiSessionTokenError;
use crate::user_bulk_create::key::KeyOperation;
use crate::user_management::{CreateEffects, CreateRun};
use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::agent_identity::error::AgentIdentityError;
use betterlite_auth::identity::MicrosoftInteractiveSubject;
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::sso_types::identity::{OpenIdIdentity, ParsedOpenIdResult};
use betterlite_auth::sso_types::roles::has_admin_ui_access;
use betterlite_config::sso_browser_session::{Access, Policy};
use betterlite_config::sso_identity_bridge::SsoIdentityBridgeSettings;
use betterlite_config::types::Config;
use betterlite_db::key_user_writes::KeyUserWriteError;
use betterlite_db::sso_assertion_rows::PostgresAssertionRows;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_mcp::sso_assertions::assertion::SsoIdentityAssertion;
use betterlite_mcp::sso_assertions::store::DbSsoAssertionStore;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::fmt;
use thiserror::Error;

static MAPPING_ATTRIBUTES: OpenIdIdentity = OpenIdIdentity {
    id: None,
    email: None,
    first_name: None,
    last_name: None,
    display_name: None,
    picture: None,
    provider: None,
    team_ids: Vec::new(),
    user_role: None,
    extra_fields: None,
};

#[derive(Debug, Error)]
pub enum SessionError {
    #[error(transparent)]
    Denied(#[from] Box<ProxyException>),
    #[error(transparent)]
    Hook(#[from] HookError),
    #[error("the SSO identity has no user values")]
    NoValues,
    #[error("the user budget is invalid")]
    Budget(#[from] rust_decimal::Error),
    #[error("JWT role synchronization failed")]
    Sync(#[from] SsoJwtError),
    #[error("the dashboard credential could not be issued")]
    Credential(#[source] Box<LoginError>),
    #[error("administrator promotion failed")]
    Promotion(#[from] KeyUserWriteError),
    #[error(transparent)]
    Enrollment(#[from] AgentIdentityError),
    #[error(transparent)]
    Signing(#[from] UiSessionTokenError),
    #[error(transparent)]
    Redirect(#[from] SsoReturnTargetError),
}

impl From<LoginError> for SessionError {
    fn from(error: LoginError) -> Self {
        Self::Credential(Box::new(error))
    }
}

pub struct DashboardKey<'user> {
    pub request_type: KeyOperation,
    pub table_name: KeyOperation,
    pub llm_router: Option<()>,
    pub team_id: &'static str,
    pub duration: &'user str,
    pub key_max_budget: Option<Decimal>,
    pub spend: Decimal,
    pub aliases: BTreeMap<String, String>,
    pub config: BTreeMap<String, String>,
    pub values: &'user SsoUserDefinedValues,
}

pub struct Issued {
    pub user_id: String,
    pub token: SecretString,
}

// B893 lives in the host crate, above management. Unlike password login this write must select the key table alone.
#[async_trait]
pub trait DashboardKeys: Send + Sync {
    async fn generate(&self, key: DashboardKey<'_>) -> Result<Issued, LoginError>;
}

pub struct Callback<'login> {
    pub result: ProviderResult<'login>,
    pub generic_client_id: Option<&'login str>,
    pub access_claims: Option<&'login TypedValue>,
    pub received: Option<&'login TypedValue>,
    pub subject: Option<&'login MicrosoftInteractiveSubject>,
    pub assertion: Option<&'login SsoIdentityAssertion>,
    pub base_url: &'login str,
    pub root_path: &'login str,
    pub secure: bool,
    pub return_to: Option<&'login str>,
    pub control_plane_url: Option<&'login str>,
    pub now: DateTime<Utc>,
}

impl fmt::Debug for Callback<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("Callback")
            .field("secure", &self.secure)
            .finish_non_exhaustive()
    }
}

pub struct BrowserSession<'service, E> {
    pub config: &'service Config,
    pub policy: &'service Policy,
    pub sync: SsoSync<'service>,
    pub hook: Option<&'service CustomSso>,
    pub keys: Option<&'service dyn DashboardKeys>,
    pub experimental: &'service dyn ExperimentalIssuer,
    pub enroller: &'service E,
    pub assertions: &'service DbSsoAssertionStore<PostgresAssertionRows>,
    pub bridge: &'service SsoIdentityBridgeSettings,
}

impl<E> BrowserSession<'_, E>
where
    E: InteractiveEnroller + Sync,
{
    pub async fn issue<F, R, U>(
        &self,
        run: &CreateRun<'_, F>,
        input: &Callback<'_>,
        caches: LoginCodeCaches<'_, R, U>,
    ) -> Result<Response, SessionError>
    where
        F: CreateEffects,
        R: LoginCodeCache,
        U: LoginCodeCache,
    {
        let keys = self
            .keys
            .ok_or_else(|| Box::new(rejection(500, "None", "A database is required for SSO.")))?;
        let parsed = extract(input.result, self.policy, input.generic_client_id)?;
        tracing::info!(?input, "SSO callback");
        let values = self.reconcile(run, input, &parsed).await?;
        tracing::info!("Creating dashboard key for reconciled SSO user");
        let issued = keys
            .generate(DashboardKey {
                request_type: KeyOperation::Key,
                table_name: KeyOperation::Key,
                llm_router: None,
                team_id: UI_TEAM_ID,
                duration: &self.config.sections.ui_session_token.duration,
                key_max_budget: self.config.sections.password_login.budget,
                spend: Decimal::ZERO,
                aliases: BTreeMap::new(),
                config: BTreeMap::new(),
                values: &values,
            })
            .await?;
        let role = self
            .authorize(&issued.user_id, values.user_role.as_deref(), input)
            .await?;
        let token = self.sign(
            SessionIdentity {
                issued,
                role,
                email: parsed.user_email,
            },
            &values,
            input.now,
            run.settings.zones,
        )?;
        self.redirect(input, &token, caches).await
    }

    async fn reconcile<F>(
        &self,
        run: &CreateRun<'_, F>,
        input: &Callback<'_>,
        parsed: &ParsedOpenIdResult,
    ) -> Result<SsoUserDefinedValues, SessionError>
    where
        F: CreateEffects,
    {
        let defaults = match self.hook {
            Some(hook) => hook.call(input.result).await?,
            None => self.defaults(parsed)?,
        };
        verify_group(input.result, &self.policy.access)?;
        let identity = match input.result {
            ProviderResult::Custom(openid) => SsoUserIdentity::Custom(openid),
            ProviderResult::Plain(openid) => SsoUserIdentity::Plain(openid),
            ProviderResult::Mapping(_) => SsoUserIdentity::Plain(&MAPPING_ATTRIBUTES),
            ProviderResult::Absent => SsoUserIdentity::Absent,
        };
        let mut info =
            Box::pin(
                self.sync
                    .get_user_info(run, identity, parsed.user_id.as_deref(), defaults),
            )
            .await;
        let claims = input
            .access_claims
            .filter(|claims| {
                claims
                    .json
                    .as_object()
                    .is_some_and(|fields| !fields.is_empty())
            })
            .or(input.received);
        self.sync
            .sync_role_from_jwt_map(claims, info.user.as_mut(), info.values.as_mut())
            .await?;
        apply_user_info_values(info.user.as_ref(), info.values).ok_or(SessionError::NoValues)
    }

    fn defaults(
        &self,
        parsed: &ParsedOpenIdResult,
    ) -> Result<Option<SsoUserDefinedValues>, SessionError> {
        let Some(id) = &parsed.user_id else {
            return Ok(None);
        };
        let settings = self.sync.settings;
        let max_budget = settings
            .max_internal_user_budget
            .as_ref()
            .map(|number| {
                let text = number.to_string();
                text.parse::<Decimal>()
                    .or_else(|_error| Decimal::from_scientific(&text))
            })
            .transpose()?;
        Ok(Some(SsoUserDefinedValues {
            models: Vec::new(),
            user_id: id.clone(),
            user_email: parsed.user_email.clone(),
            user_role: parsed.user_role.clone(),
            max_budget,
            budget_duration: settings.internal_user_budget_duration.clone(),
        }))
    }

    async fn authorize(
        &self,
        id: &str,
        role: Option<&str>,
        input: &Callback<'_>,
    ) -> Result<String, SessionError> {
        let mut effective = role.unwrap_or(INTERNAL_USER_VIEWER_ROLE).to_owned();
        if !id.is_empty() {
            effective = self.sync.promote_proxy_admin(id, effective).await?;
        }
        if self.policy.access == Access::Admin && !has_admin_ui_access(&effective) {
            return Err(SessionError::Denied(Box::new(rejection(
                401,
                "None",
                "Administrator access is required.",
            ))));
        }
        enroll_microsoft_subject(input.subject, Some(id), self.enroller).await?;
        if !id.is_empty() {
            self.assertions.retain(id, input.assertion).await;
            warn_uncaptured(self.bridge, input.assertion, self.assertions).await;
        }
        Ok(effective)
    }
}
