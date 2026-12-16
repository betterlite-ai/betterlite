use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_logging::budget_email::event::{EntityType, WebhookEvent, WebhookEventType};
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use crate::bulk_team_removal::caller::RemovalCaller;
use crate::bulk_team_removal::error::BulkRemovalError;
use crate::key_event_sinks::ports::KeyCreatedMailer;
use crate::user_delete::audit::{UserAudit, UserAuditError, UserAuditSubject};
use crate::user_delete::error::UserDeleteError;

// NewUserResponse, read only for the invitation event the created hook builds
#[derive(Debug, Clone, Default)]
pub struct CreatedUser {
    pub token: Option<SecretString>,
    pub spend: Option<Decimal>,
    pub max_budget: Option<Decimal>,
    pub user_id: Option<String>,
    pub user_email: Option<String>,
    pub team_id: Option<String>,
    pub key_alias: Option<String>,
}

#[async_trait]
pub trait CreatedUserDirectory: Send + Sync {
    async fn find_by_id(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserDeleteError>;
}

// the audit try's failures, one warning text each; none of them reaches /user/new
#[derive(Debug, thiserror::Error)]
pub enum CreatedAuditError {
    #[error("{}", CommonProxyErrors::DbNotConnectedError.as_str())]
    NoDatabase,
    #[error("no user_id returned for the newly created user")]
    MissingUserId,
    #[error("no user row found for user_id={user_id}")]
    MissingRow { user_id: String },
    #[error(transparent)]
    Directory(#[from] UserDeleteError),
    #[error(transparent)]
    Audit(#[from] UserAuditError),
}

#[derive(Debug, thiserror::Error)]
pub enum UserCreatedHookError {
    #[error("the created user hook caller cannot be read")]
    Caller(#[from] BulkRemovalError),
    #[error(
        "Email alerting not setup on config.yaml. Please set `alerting=['email']. \nDocs: https://docs.litellm.ai/docs/proxy/email`"
    )]
    EmailAlertingNotSetup,
}

pub struct UserCreatedHook<'deps> {
    // general_settings.alerting; the enterprise email loggers are not built
    pub alerting: &'deps [String],
    pub mailer: Arc<dyn KeyCreatedMailer>,
    // prisma_client: absent on a proxy without a database, where the audit try warns and returns
    pub directory: Option<&'deps dyn CreatedUserDirectory>,
    pub audit: &'deps dyn UserAudit,
    pub tasks: &'deps TaskTracker,
}

impl UserCreatedHook<'_> {
    // async_user_created_hook: the invitation email first, then the audit try
    pub async fn run(
        &self,
        send_invite_email: Option<bool>,
        response: &CreatedUser,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), UserCreatedHookError> {
        let caller = RemovalCaller::from_auth(auth)?;
        let event = created_event(response);
        let sent_via_v2 = invitation_via_v2(send_invite_email);
        if send_invite_email == Some(true) && !sent_via_v2 {
            self.send_legacy_v1(&event)?;
        }
        self.create_audit(response, &caller).await;
        Ok(())
    }

    // send_legacy_v1_user_invitation_email, through B4023's KeyCreatedMailer
    fn send_legacy_v1(&self, event: &WebhookEvent) -> Result<(), UserCreatedHookError> {
        if !self
            .alerting
            .iter()
            .any(|destination| destination == "email")
        {
            return Err(UserCreatedHookError::EmailAlertingNotSetup);
        }
        let mailer = Arc::clone(&self.mailer);
        let delivered = event.clone();
        let _task = self
            .tasks
            .spawn(async move { mailer.send(delivered).await });
        Ok(())
    }

    async fn create_audit(&self, response: &CreatedUser, caller: &RemovalCaller) {
        if let Err(error) = self.schedule_audit(response, caller).await {
            tracing::warn!("Unable to create audit log for user on `/user/new` - {error}");
        }
    }

    async fn schedule_audit(
        &self,
        response: &CreatedUser,
        caller: &RemovalCaller,
    ) -> Result<(), CreatedAuditError> {
        let Some(directory) = self.directory else {
            return Err(CreatedAuditError::NoDatabase);
        };
        let Some(user_id) = response.user_id.as_deref() else {
            return Err(CreatedAuditError::MissingUserId);
        };
        let user =
            directory
                .find_by_id(user_id)
                .await?
                .ok_or_else(|| CreatedAuditError::MissingRow {
                    user_id: user_id.to_owned(),
                })?;
        // LiteLLM passes user_api_key_dict.user_id as create_internal_user_audit_log's changed-by
        self.audit.schedule_created(&UserAuditSubject {
            user: &user,
            caller: &caller.identity(),
            changed_by: caller.user_id.as_deref(),
        })?;
        Ok(())
    }
}

// _send_v2_user_invitation_emails: the enterprise import fails, so it warns and reports no delivery
fn invitation_via_v2(send_invite_email: Option<bool>) -> bool {
    if send_invite_email != Some(true) {
        return false;
    }
    tracing::warn!(
        "Defaulting to using Legacy Email Hooks.{}",
        CommonProxyErrors::MissingEnterprisePackage.as_str()
    );
    false
}

// async_send_user_invitation_email's WebhookEvent
#[must_use]
pub fn created_event(user: &CreatedUser) -> WebhookEvent {
    WebhookEvent {
        event: WebhookEventType::InternalUserCreated,
        event_message: "Welcome to LiteLLM Proxy".to_owned(),
        event_group: EntityType::User,
        spend: user.spend.unwrap_or(Decimal::ZERO),
        max_budget: user.max_budget,
        soft_budget: None,
        token: user.token.clone(),
        customer_id: None,
        user_id: user.user_id.clone(),
        team_id: user.team_id.clone(),
        team_alias: None,
        organization_id: None,
        user_email: user.user_email.clone(),
        key_alias: user.key_alias.clone(),
        projected_exceeded_date: None,
        projected_spend: None,
        alert_emails: None,
        max_budget_alert_emails: None,
    }
}
