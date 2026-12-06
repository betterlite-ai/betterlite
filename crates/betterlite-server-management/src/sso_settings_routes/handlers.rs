use std::collections::BTreeMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::sso_mappings::repository::SsoSettingsRows as _;
use betterlite_auth::sso_resolution::{resolve_sso_config, sso_field_env_vars};
use betterlite_auth::sso_types::decode::decode_sso_record;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_base::auth_context::AuthContext;
use secrecy::SecretString;

use crate::config_override_support::environment::{EnvironmentBatch, EnvironmentSnapshot};
use crate::env_value_codec::{decrypt_env, encrypt_env};

use super::decode::{decode_mapping_row, decode_stored_sso_settings};
use super::error::SsoSettingsError;
use super::masking::mask_sso_secrets;
use super::models::{SsoSettingsResponse, SsoUpdateResponse};
use super::schema::sso_field_schema;
use super::state::{
    EnvironmentVariablesStore, SsoAuditEntry, SsoEnvironment, SsoRouteState, SsoSettingsDatabase,
    audit_caller_identity, submit_sso_audit_log,
};

// get_sso_settings: the resolved record, masked, with the resolver's own provenance.
pub(crate) async fn get_sso_settings(State(state): State<SsoRouteState>) -> Response {
    match read(&state).await {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn read(state: &SsoRouteState) -> Result<SsoSettingsResponse, SsoSettingsError> {
    let database = state
        .settings
        .database
        .as_ref()
        .ok_or(SsoSettingsError::DatabaseNotConnected)?;
    let stored = database.rows.stored_sso_settings().await?;
    let settings = stored
        .as_deref()
        .map(decode_mapping_row)
        .transpose()?
        .flatten();
    let environment = environment_values(&state.settings.environment.snapshot());
    let resolved = resolve_sso_config(
        settings.as_ref(),
        &environment,
        state.settings.cipher.as_ref(),
    )?;
    let JsonValue::Object(values) = serde_json::to_value(&resolved.config)? else {
        return Err(SsoSettingsError::ModelDump);
    };
    Ok(SsoSettingsResponse {
        values: mask_sso_secrets(values),
        provenance: resolved.provenance,
        field_schema: sso_field_schema(),
    })
}

fn environment_values(snapshot: &EnvironmentSnapshot) -> BTreeMap<String, SecretString> {
    snapshot
        .values
        .iter()
        .map(|(name, value)| (name.clone(), SecretString::from(value.clone())))
        .collect()
}

// update_sso_settings: reload, publish, encrypt, upsert, audit, then the legacy environment cleanup.
pub(crate) async fn update_sso_settings(
    State(state): State<SsoRouteState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let principal = caller.as_ref().map(|Extension(context)| &context.principal);
    match update(&state, principal, &body).await {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn update(
    state: &SsoRouteState,
    principal: Option<&Principal>,
    body: &[u8],
) -> Result<SsoUpdateResponse, SsoSettingsError> {
    let config = decode_sso_record(body).map_err(SsoSettingsError::Request)?;
    let database = state
        .settings
        .database
        .as_ref()
        .ok_or(SsoSettingsError::DatabaseNotConnected)?;
    if !state.settings.store_model_in_db.enabled() {
        return Err(SsoSettingsError::StorageDisabled);
    }
    let before = read_before_image(database, state.settings.cipher.as_ref()).await?;
    state.overlay.reload_config().await?;
    let JsonValue::Object(settings) = serde_json::to_value(&config)? else {
        return Err(SsoSettingsError::ModelDump);
    };
    state
        .settings
        .environment
        .apply(&environment_batch(&settings));
    let encrypted = encrypt_env(&settings, state.settings.cipher.as_ref(), None)?;
    let stored = serde_json::to_string(&encrypted)?;
    database.writer.upsert_sso_settings(&stored).await?;
    let caller = audit_caller_identity(principal);
    submit_sso_audit_log(
        state.settings.audit.as_ref(),
        SsoAuditEntry {
            before: before.as_ref(),
            after: &JsonValue::Object(settings.clone()),
            caller: &caller,
        },
    );
    cleanup_environment_variables(database.environment_variables.as_ref()).await?;
    Ok(SsoUpdateResponse {
        message: "SSO settings updated successfully",
        status: "success",
        settings,
    })
}

// The stored row as the audit before-image: legacy JSON text parsed once more, then decrypted.
async fn read_before_image(
    database: &SsoSettingsDatabase,
    cipher: &DbCipher,
) -> Result<Option<JsonValue>, SsoSettingsError> {
    let stored = database.rows.stored_sso_settings().await?;
    let entries = stored
        .as_deref()
        .map(decode_stored_sso_settings)
        .transpose()?
        .flatten();
    Ok(entries.map(|mapping| {
        let variables: JsonMap = mapping.into_iter().collect();
        JsonValue::Object(decrypt_env(&variables, cipher))
    }))
}

fn environment_batch(settings: &JsonMap) -> EnvironmentBatch {
    let changes = sso_field_env_vars()
        .into_iter()
        .map(|(field, env_var)| {
            let value = match settings.get(field) {
                Some(JsonValue::String(text)) if !text.is_empty() => Some(text.clone()),
                Some(
                    JsonValue::Null
                    | JsonValue::String(_)
                    | JsonValue::Bool(_)
                    | JsonValue::Number(_)
                    | JsonValue::Array(_)
                    | JsonValue::Object(_),
                )
                | None => None,
            };
            (env_var.to_owned(), value)
        })
        .collect();
    EnvironmentBatch { changes }
}

// The cleanup runs after the SSO row and the runtime values changed, so its failure never rolls them back.
async fn cleanup_environment_variables(
    store: &dyn EnvironmentVariablesStore,
) -> Result<(), SsoSettingsError> {
    let Some(stored) = store.environment_variables().await.map_err(|error| {
        SsoSettingsError::Cleanup(format!("Error updating environment_variables: {error}"))
    })?
    else {
        return Ok(());
    };
    let mut entries = match stored {
        JsonData::Null => BTreeMap::new(),
        JsonData::Object(entries) => entries,
        // a legacy row stores the mapping as JSON text
        JsonData::String(text) => match decode_stored_sso_settings(text.as_bytes()) {
            Ok(Some(entries)) => entries,
            Ok(None) => BTreeMap::new(),
            Err(_) => {
                return Err(SsoSettingsError::Cleanup(String::from(
                    "Error updating environment_variables: the environment_variables row is not valid JSON",
                )));
            }
        },
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::Array(_) => {
            return Err(SsoSettingsError::Cleanup(String::from(
                "Error updating environment_variables: the environment_variables row is not a JSON object",
            )));
        }
    };
    let names = sso_field_env_vars();
    entries.retain(|name, _| !names.values().any(|env_var| *env_var == name.as_str()));
    store
        .update_environment_variables(&entries)
        .await
        .map_err(|error| {
            SsoSettingsError::Cleanup(format!("Error updating environment_variables: {error}"))
        })?;
    store.invalidate_environment().await.map_err(|error| {
        SsoSettingsError::Cleanup(format!("Error updating environment_variables: {error}"))
    })?;
    Ok(())
}
