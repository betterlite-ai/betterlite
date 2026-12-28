use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::budget_email::event::WebhookEvent;
use betterlite_logging::budget_email::sender::EmailSender;
use betterlite_logging::key_invitation_email::KeyInvitationEmailer;
use betterlite_logging::smtp_send::{SendEmailError, send_email};
use betterlite_server_management::key_event_sinks::ports::KeyCreatedMailer;
use betterlite_server_management::user_invitation::InvitationLinks;

use crate::state::ServerState;

pub(in crate::routes) struct InviteMailer {
    pub(in crate::routes) server: Arc<ServerState>,
    pub(in crate::routes) stores: Option<RoutedStores>,
}

#[async_trait]
impl KeyCreatedMailer for InviteMailer {
    async fn send(&self, event: WebhookEvent) {
        let Some(stores) = self.stores.as_ref() else {
            return;
        };
        let invitations = InvitationLinks {
            store: stores.writer.as_ref().clone(),
            proxy_admin_name: LITELLM_PROXY_ADMIN_NAME.to_owned(),
        };
        let emailer = KeyInvitationEmailer {
            alerting: Some(&[AlertDestination::Email]),
            environment: &self.server.shared.environment,
            database: Some(stores),
            sender: self,
            invitation_creator: &invitations,
        };
        let _sent = emailer.send_key_created_or_user_invited_email(&event).await;
    }
}

#[async_trait]
impl EmailSender for InviteMailer {
    async fn send(
        &self,
        receiver: Option<&str>,
        subject: &str,
        html: &str,
    ) -> Result<(), SendEmailError> {
        send_email(
            &self.server.config.sections.smtp_transport,
            receiver,
            Some(subject),
            Some(html),
        )
        .await
    }
}
