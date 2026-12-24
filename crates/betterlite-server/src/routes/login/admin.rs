use super::state::LoginState;
use crate::key_persistence::writes::{WriteError, user_write};
use crate::state::audit_sink;
use crate::state::auth_key_lookup::Slot;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::key_user_writes::columns::UserWrite;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_management::key_patch_fields::Row;
use betterlite_server_management::password_login::error::LoginError;
use betterlite_server_management::password_login::error::rejection;
use betterlite_server_management::ui_sessions::postgres::PostgresUiSessions;
use betterlite_server_management::user_update::store::{PostgresUserUpdates, WriteFieldsError};
use std::collections::BTreeMap;
use std::sync::Arc;
use uuid::Uuid;

pub(super) fn effects(state: &LoginState) -> Result<PostgresUserUpdates, LoginError> {
    let caller_auth = admin_identity()?;
    let parts = audit_sink::Slot::parts(&state.server);
    let hashing = Arc::clone(&state.hashing);
    let breach = Arc::clone(&state.breach);
    Ok(PostgresUserUpdates {
        store: state
            .database
            .as_ref()
            .map(|stores| Arc::clone(&stores.writer)),
        policy: state.server.config.sections.password_policy.clone(),
        hashing,
        breach,
        flags: FeatureFlags {
            otel_v2_enabled: false,
        },
        cipher: StoredCipher {
            settings: state.server.config.general_settings.cipher.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        },
        availability: Availability::default(),
        sessions: state.database.as_ref().map(|stores| {
            Arc::new(PostgresUiSessions {
                store: Arc::clone(&stores.writer),
            })
        }),
        caller_auth,
        changed_by: None,
        audit: None,
        audit_spawner: Arc::clone(&parts.spawner),
        caller: CallerIdentity::default(),
        proxy_admin_name: None,
        invalidation: Slot::composed(&state.server.auth_key_lookup)
            .map(|composed| Arc::clone(&composed.invalidation)),
        spend_layers: None,
        spend_batch: Arc::clone(&state.server.virtual_key_auth.counters),
        new_user_id: Arc::new(|| Uuid::new_v4().to_string()),
        write_fields: map_user,
    })
}

fn admin_identity() -> Result<UserAPIKeyAuth, LoginError> {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "user_role".to_owned(),
        JsonData::String("proxy_admin".to_owned()),
    )])))
    .map_err(|_error| {
        LoginError::from(rejection(
            500,
            "None",
            "Login identity could not be constructed.",
        ))
    })
}

fn map_user(row: &Row) -> Result<UserWrite, WriteFieldsError> {
    user_write(row).map_err(|error| match error {
        WriteError::UnknownKey { field } => WriteFieldsError::UnknownKey { field },
        WriteError::UnknownUser { field } => WriteFieldsError::UnknownUser { field },
        WriteError::Column { field } => WriteFieldsError::Column { field },
    })
}
