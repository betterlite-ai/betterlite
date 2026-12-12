use super::{Engine, error::RouteError};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::budget_email::event::WebhookEvent;
use betterlite_logging::budget_email::sender::EmailSender;
use betterlite_logging::key_invitation_email::KeyInvitationEmailer;
use betterlite_logging::smtp_send::{SendEmailError, send_email};
use betterlite_server_base::audit_events::callbacks::TrackerSpawner;
use betterlite_server_base::key_fields::base::GenerateRequestBase;
use betterlite_server_base::key_fields::decode::decode_group;
use betterlite_server_management::key_event_sinks::ports::KeyCreatedMailer;
use betterlite_server_management::proxy_request_contracts::user::NewUserRequest;
use betterlite_server_management::user_delete::audit::SinkUserAudit;
use betterlite_server_management::user_delete::hook::{CreatedUser, UserCreatedHook};
use betterlite_server_management::user_delete::postgres::PostgresCreatedUserDirectory;
use betterlite_server_management::user_invitation::InvitationLinks;
use betterlite_server_management::user_management::fields::Fields;
use std::sync::Arc;
use tokio_util::task::TaskTracker;

pub(super) fn schedule(
    engine: &Arc<Engine>,
    request: &NewUserRequest,
    response: &Fields,
    auth: &UserAPIKeyAuth,
    tasks: &TaskTracker,
) {
    let owned_engine = Arc::clone(engine);
    let data = request.clone();
    let result = response.clone();
    let caller = auth.clone();
    let tracker = tasks.clone();
    let _task = tasks.spawn(async move {
        if let Err(error) = deliver(&owned_engine, &data, &result, &caller, &tracker).await {
            tracing::error!(%error, "/user/new: creation hook failed");
        }
    });
}

async fn deliver(
    engine: &Arc<Engine>,
    data: &NewUserRequest,
    fields: &Fields,
    caller: &UserAPIKeyAuth,
    tasks: &TaskTracker,
) -> Result<(), RouteError> {
    let base: GenerateRequestBase = decode_group(fields)?;
    let response =
        NewUserRequest::from_value(&serde_json::to_value(fields)?).map_err(RouteError::Contract)?;
    let created = CreatedUser {
        token: None,
        spend: base.spend.flatten().map(|amount| amount.0),
        max_budget: response.max_budget.map(|amount| amount.0),
        user_id: base.user_id.flatten(),
        user_email: response.user_email,
        team_id: base.team_id.flatten(),
        key_alias: base.key_alias.flatten(),
    };
    let (Some(store), Some(sink)) = (&engine.store, &engine.audit) else {
        return Ok(());
    };
    let directory = PostgresCreatedUserDirectory { store };
    let audit = SinkUserAudit {
        sink: Arc::clone(sink),
        spawner: Arc::new(TrackerSpawner {
            tasks: tasks.clone(),
        }),
        litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
    };
    UserCreatedHook {
        alerting: &engine.server.config.sections.user_delete.alerting,
        mailer: Arc::new(Mailer {
            engine: Arc::clone(engine),
        }),
        directory: Some(&directory),
        audit: &audit,
        tasks,
    }
    .run(data.send_invite_email, &created, caller)
    .await?;
    Ok(())
}

struct Mailer {
    engine: Arc<Engine>,
}
#[async_trait]
impl KeyCreatedMailer for Mailer {
    async fn send(&self, event: WebhookEvent) {
        let Some(store) = self.engine.store.as_deref() else {
            return;
        };
        let invitations = InvitationLinks {
            store: store.clone(),
            proxy_admin_name: LITELLM_PROXY_ADMIN_NAME.to_owned(),
        };
        let emailer = KeyInvitationEmailer {
            alerting: Some(&[AlertDestination::Email]),
            environment: &self.engine.server.shared.environment,
            database: Some(store),
            sender: self,
            invitation_creator: &invitations,
        };
        let _sent = emailer.send_key_created_or_user_invited_email(&event).await;
    }
}
#[async_trait]
impl EmailSender for Mailer {
    async fn send(
        &self,
        receiver: Option<&str>,
        subject: &str,
        html: &str,
    ) -> Result<(), SendEmailError> {
        send_email(
            &self.engine.server.config.sections.smtp_transport,
            receiver,
            Some(subject),
            Some(html),
        )
        .await
    }
}
