use std::sync::{Arc, Mutex, PoisonError};
use std::{convert::Infallible, future::ready};

use async_trait::async_trait;
use betterlite_config::sections::key_event_sinks::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::hash_token_if_needed;
use betterlite_secret_managers::secret_contracts::{
    BaseSecretManager, SecretFuture,
    options::{DeleteOptions, SecretOptions, SecretWrite},
};
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_management::key_event_sinks::email::LegacyEmail;
use betterlite_server_management::key_event_sinks::ports::KeyCreatedMailer;
use betterlite_server_management::key_event_sinks::secrets::SecretSink;
use betterlite_server_management::key_event_sinks::team_params::TeamSecretSettings;
use betterlite_server_management::key_events::KeyEvents;
use betterlite_server_management::key_events::audit::KeyEventAudit;
use betterlite_server_management::key_events::effects::KeyEventEffects;
use betterlite_server_management::key_events::error::KeyEventError;
use betterlite_server_management::key_events::types::{
    DeletedEvent, GeneratedEvent, KeyEvent, KeyEventCaller, RotatedEvent, UpdatedEvent,
};
use betterlite_server_management::key_patch_fields::Row;
use betterlite_server_management::key_rotation_write::effects::RotatedDelivery;
use betterlite_server_management::key_update_write::effects::UpdatedDelivery;
use betterlite_server_management::ui_session_cleanup::error::HookError;
use betterlite_server_management::ui_session_cleanup::ports::{DeletedKeyHook, DeletedKeyHookCall};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::task::TaskTracker;

use crate::app::spend::cli_writer_store;
use crate::key_create::effects::GeneratedDelivery;
use crate::routes::user_management::mailer::InviteMailer;
use crate::state::ServerState;
use crate::state::audit_sink;

pub(in crate::routes) struct KeyEventDispatch {
    pub(in crate::routes) audit: KeyEventAudit,
    pub(in crate::routes) settings: Settings,
    pub(in crate::routes) alerting: Vec<String>,
    pub(in crate::routes) mailer: Arc<dyn KeyCreatedMailer>,
    pub(in crate::routes) tasks: Arc<Mutex<TaskTracker>>,
}

pub(in crate::routes) fn configured(state: &Arc<ServerState>) -> KeyEventDispatch {
    let mailer: Arc<dyn KeyCreatedMailer> = Arc::new(InviteMailer {
        server: Arc::clone(state),
        store: cli_writer_store(state),
    });
    KeyEventDispatch {
        audit: audit_sink::Slot::parts(state).key_audit(),
        settings: state.config.sections.key_event_sinks.clone(),
        alerting: state.config.sections.user_delete.alerting.clone(),
        mailer,
        tasks: Arc::clone(&state.audit_sink.tasks),
    }
}

pub(super) fn updated(
    data: UpdateKeyRequest,
    row: LiteLLMVerificationToken,
    response: Option<&Row>,
) -> UpdatedEvent {
    let envelope = response.map_or(JsonData::Null, |stored| {
        let token = data
            .base
            .key_fields
            .key
            .as_ref()
            .and_then(Option::as_ref)
            .map_or(JsonData::Null, |key| {
                JsonData::String(hash_token_if_needed(key.expose_secret()))
            });
        JsonData::Object(Row::from([
            (String::from("token"), token),
            (String::from("data"), JsonData::Object(stored.clone())),
        ]))
    });
    UpdatedEvent {
        data,
        row,
        response: envelope,
    }
}

impl KeyEventDispatch {
    async fn dispatch_rotated(
        &self,
        event: RotatedEvent,
        caller: KeyEventCaller,
        changed_by: Option<String>,
    ) {
        let result = self
            .dispatch_event(
                &KeyEvent::Rotated(Box::new(event)),
                &caller,
                changed_by.as_deref(),
            )
            .await;
        match result {
            Ok(()) => (),
            Err(error) => tracing::warn!(error = %error, "rotated key event dispatch failed"),
        }
    }

    async fn dispatch_and_warn(
        &self,
        event: KeyEvent,
        caller: KeyEventCaller,
        changed_by: Option<String>,
        event_type: &'static str,
    ) {
        if let Err(error) = self
            .dispatch_event(&event, &caller, changed_by.as_deref())
            .await
        {
            tracing::warn!(error = %error, event_type, "key event dispatch failed");
        }
    }

    async fn dispatch_event(
        &self,
        event: &KeyEvent,
        caller: &KeyEventCaller,
        changed_by: Option<&str>,
    ) -> Result<(), KeyEventError<NoSecretManager>> {
        let tasks = self
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let email = LegacyEmail {
            alerting: &self.alerting,
            mailer: Arc::clone(&self.mailer),
            tasks: &tasks,
        };
        let secrets: SecretSink<'_, NoSecretManager> = SecretSink {
            settings: &self.settings,
            manager: None,
            teams: None,
        };
        let effects = KeyEventEffects {
            secrets,
            email: &email,
        };
        let dispatch = KeyEvents {
            audit: &self.audit,
            effects,
        };
        dispatch.dispatch(event, caller, changed_by).await
    }
}

#[async_trait]
impl GeneratedDelivery for KeyEventDispatch {
    async fn deliver(
        self: Arc<Self>,
        event: GeneratedEvent,
        caller: KeyEventCaller,
        changed_by: Option<String>,
    ) {
        let lifecycle_event = KeyEvent::Generated(Box::new(event));
        let result = self
            .dispatch_event(&lifecycle_event, &caller, changed_by.as_deref())
            .await;
        let Err(error) = result else {
            return;
        };
        tracing::warn!(error = %error, "generated key event dispatch failed");
    }
}

#[async_trait]
impl UpdatedDelivery for KeyEventDispatch {
    async fn deliver(
        self: Arc<Self>,
        event: UpdatedEvent,
        caller: KeyEventCaller,
        changed_by: Option<String>,
    ) {
        let lifecycle_event = KeyEvent::Updated(Box::new(event));
        if let Err(error) = self
            .dispatch_event(&lifecycle_event, &caller, changed_by.as_deref())
            .await
        {
            tracing::warn!(error = %error, "updated key event dispatch failed");
        }
    }
}

#[async_trait]
impl RotatedDelivery for KeyEventDispatch {
    async fn deliver(
        self: Arc<Self>,
        event: RotatedEvent,
        caller: KeyEventCaller,
        changed_by: Option<String>,
    ) {
        self.dispatch_rotated(event, caller, changed_by).await;
    }
}

#[async_trait]
impl DeletedKeyHook for KeyEventDispatch {
    async fn deleted(&self, call: DeletedKeyHookCall<'_>) -> Result<(), HookError> {
        let request = serde_json::to_value(call.request)
            .and_then(serde_json::from_value::<JsonData>)
            .map_err(|error| HookError {
                message: error.to_string(),
            })?;
        let rows = call
            .rows
            .iter()
            .map(|row| serde_json::to_value(row).and_then(serde_json::from_value::<JsonData>))
            .collect::<Result<Vec<JsonData>, _>>()
            .map_err(|error| HookError {
                message: error.to_string(),
            })?;
        let event = DeletedEvent {
            request,
            rows,
            response: call.response.clone(),
        };
        let lifecycle_event = KeyEvent::Deleted(Box::new(event));
        let caller = call.caller.key_event_caller();
        self.dispatch_event(&lifecycle_event, &caller, call.litellm_changed_by)
            .await
            .map_err(|error| HookError {
                message: error.to_string(),
            })
    }
}

pub(in crate::routes) struct NoSecretManager;

impl BaseSecretManager for NoSecretManager {
    type Params = TeamSecretSettings;
    type Response = ();
    type Error = Infallible;

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        _secret_name: &'borrowed str,
        _options: SecretOptions<'borrowed, Self::Params>,
    ) -> SecretFuture<'borrowed, Option<SecretString>, Self::Error> {
        Box::pin(ready(Ok(None)))
    }

    fn sync_read_secret(
        &self,
        _secret_name: &str,
        _options: SecretOptions<'_, Self::Params>,
    ) -> Result<Option<SecretString>, Self::Error> {
        Ok(None)
    }

    fn async_write_secret<'borrowed>(
        &'borrowed self,
        _write: SecretWrite<'borrowed, Self::Params>,
    ) -> SecretFuture<'borrowed, Self::Response, Self::Error> {
        Box::pin(ready(Ok(())))
    }

    fn async_delete_secret<'borrowed>(
        &'borrowed self,
        _secret_name: &'borrowed str,
        _options: DeleteOptions<'borrowed, Self::Params>,
    ) -> SecretFuture<'borrowed, Self::Response, Self::Error> {
        Box::pin(ready(Ok(())))
    }
}

mod tests;
