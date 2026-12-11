use std::{convert::Infallible, future::ready, sync::Arc};

use async_trait::async_trait;
use betterlite_config::sections::key_event_sinks::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::hash_token_if_needed;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_secret_managers::secret_contracts::{
    BaseSecretManager, SecretFuture,
    options::{DeleteOptions, SecretOptions, SecretWrite},
};
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_management::key_event_sinks::email::CreatedKey;
use betterlite_server_management::key_event_sinks::secrets::SecretSink;
use betterlite_server_management::key_event_sinks::team_params::TeamSecretSettings;
use betterlite_server_management::key_events::KeyEvents;
use betterlite_server_management::key_events::audit::KeyEventAudit;
use betterlite_server_management::key_events::effects::{
    KeyEmailError, KeyEventEffects, KeyEventEmail,
};
use betterlite_server_management::key_events::types::{KeyEvent, KeyEventCaller, UpdatedEvent};
use betterlite_server_management::key_patch_fields::Row;
use betterlite_server_management::key_update_write::effects::UpdatedDelivery;
use secrecy::{ExposeSecret as _, SecretString};

use crate::routes::key_block::deps::key_audit;
use crate::state::ServerState;
use tokio_util::task::TaskTracker;

pub(super) struct UpdatedEventDispatch {
    audit: KeyEventAudit,
    settings: Settings,
}
pub(super) fn configured(
    state: &Arc<ServerState>,
    store: &PostgresStore,
    tasks: &TaskTracker,
) -> UpdatedEventDispatch {
    UpdatedEventDispatch {
        audit: key_audit(state, store, tasks),
        settings: state.config.sections.key_event_sinks.clone(),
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

#[async_trait]
impl UpdatedDelivery for UpdatedEventDispatch {
    async fn deliver(
        self: Arc<Self>,
        event: UpdatedEvent,
        caller: KeyEventCaller,
        changed_by: Option<String>,
    ) {
        let email = NoEmail;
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
        let lifecycle_event = KeyEvent::Updated(Box::new(event));
        if let Err(error) = dispatch
            .dispatch(&lifecycle_event, &caller, changed_by.as_deref())
            .await
        {
            tracing::warn!(error = %error, "updated key event dispatch failed");
        }
    }
}
struct NoEmail;

#[async_trait]
impl KeyEventEmail for NoEmail {
    async fn send_created(&self, _response: CreatedKey) -> Result<(), KeyEmailError> {
        Ok(())
    }

    async fn send_rotated(
        &self,
        _response: &str,
        _existing_key_alias: Option<&str>,
    ) -> Result<(), KeyEmailError> {
        Ok(())
    }
}

struct NoSecretManager;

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
