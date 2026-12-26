use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::smtp_transport::Settings;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::budget_email::event::WebhookEvent;
use betterlite_logging::budget_email::sender::EmailSender;
use betterlite_logging::budget_email::{BudgetEmailError, send_email_alert_using_smtp};
use betterlite_logging::key_invitation_email::KeyInvitationEmailer;
use betterlite_logging::key_invitation_email::link::{InvitationCreator, InvitationId};
use betterlite_logging::smtp_send::{SendEmailError, send_email};
use betterlite_server_management::user_invitation::InvitationLinks;

use crate::alerting::runtime::AlertRuntime;
use crate::alerting::runtime::email::LegacyEmailPort;
use crate::state::ServerState;
use crate::state::shared::shared_stores;

// the SMTP transport read once at startup, as LiteLLM reads its SMTP_* variables in send_email
#[derive(Debug)]
pub struct SmtpEmailSender {
    pub settings: Settings,
}

#[async_trait]
impl EmailSender for SmtpEmailSender {
    async fn send(
        &self,
        receiver: Option<&str>,
        subject: &str,
        html: &str,
    ) -> Result<(), SendEmailError> {
        send_email(&self.settings, receiver, Some(subject), Some(html)).await
    }
}

#[derive(Debug, thiserror::Error)]
#[error("no database is connected, so no invitation link can be created")]
pub struct NoInvitationDatabase;

// without a database construct_user_invitation_link returns the base url before it creates a link
pub struct NoInvitations;

#[async_trait]
impl InvitationCreator for NoInvitations {
    type Error = NoInvitationDatabase;

    async fn create_for_user(&self, _user_id: &str) -> Result<InvitationId, NoInvitationDatabase> {
        Err(NoInvitationDatabase)
    }
}

// the legacy email hooks behind B4022's budget email and B4023's invitations; the runtime is weak since it owns this port
pub struct LegacyEmailDelivery<C> {
    pub runtime: Weak<AlertRuntime>,
    pub environment: BTreeMap<String, String>,
    pub sender: SmtpEmailSender,
    pub database: Option<RoutedStores>,
    pub invitations: C,
}

#[async_trait]
impl<C> LegacyEmailPort for LegacyEmailDelivery<C>
where
    C: InvitationCreator,
{
    async fn send_budget_email(
        &self,
        event: &WebhookEvent,
        alert_type: AlertType,
    ) -> Result<(), BudgetEmailError> {
        let database = self.database.as_ref();
        let environment = &self.environment;
        send_email_alert_using_smtp(event, alert_type, environment, database, &self.sender).await?;
        Ok(())
    }

    async fn send_key_invitation_email(&self, event: &WebhookEvent) -> bool {
        // the invitation hook reads the alerting list each time, so a reload that adds email applies at once
        let alerting = self
            .runtime
            .upgrade()
            .and_then(|runtime| runtime.snapshot().settings.alerting);
        let emailer = KeyInvitationEmailer {
            alerting: alerting.as_deref(),
            environment: &self.environment,
            database: self.database.as_ref(),
            sender: &self.sender,
            invitation_creator: &self.invitations,
        };
        emailer.send_key_created_or_user_invited_email(event).await
    }
}

pub(super) fn legacy_email(state: &ServerState) -> Arc<dyn LegacyEmailPort> {
    let runtime = Arc::downgrade(&state.shared.proxy_logging.slack_alerting());
    let environment = state.shared.environment.clone();
    let sender = SmtpEmailSender {
        settings: state.config.sections.smtp_transport.clone(),
    };
    let database = shared_stores(&state.shared);
    if let Some(store) = state.shared.db.as_deref() {
        let invitations = InvitationLinks {
            store: PostgresStore::clone(store),
            proxy_admin_name: LITELLM_PROXY_ADMIN_NAME.to_owned(),
        };
        return Arc::new(LegacyEmailDelivery {
            runtime,
            environment,
            sender,
            database,
            invitations,
        });
    }
    Arc::new(LegacyEmailDelivery {
        runtime,
        environment,
        sender,
        database,
        invitations: NoInvitations,
    })
}
