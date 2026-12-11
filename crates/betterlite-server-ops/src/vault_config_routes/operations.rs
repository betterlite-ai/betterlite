use super::{
    error::RouteError,
    state::{ControlBridge, Runtime, VaultState},
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_openai::openai_base_config::Object;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server_base::audit_events::{enums::AuditAction, identity::CallerIdentity};
use betterlite_server_management::{
    config_override_support::{
        audit::{OverrideAuditEntry, submit_override_audit_log},
        decode::decode_stored_override,
        environment::{EnvironmentSnapshot, project_environment},
        masking::mask_sensitive_fields,
        models::{ConfigOverrideSettingsResponse, OverrideKind, field_schema},
        state::{SecretManagerControl as _, clear_hashicorp_vault_state},
    },
    env_value_codec::{decrypt_env, encrypt_env},
};
use serde::Serialize;
use std::sync::PoisonError;

const KIND: OverrideKind = OverrideKind::HashicorpVault;
#[derive(Serialize)]
pub(super) struct Success {
    pub status: &'static str,
    pub message: String,
}
pub(super) struct Actor {
    pub caller: CallerIdentity,
    pub changed_by: Option<String>,
}

pub(super) async fn read(state: &VaultState) -> Result<ConfigOverrideSettingsResponse, RouteError> {
    let database = state.database.as_ref().ok_or(RouteError::NoDatabase)?;
    let row = database.read().await?;
    let values = prior(state, row.as_ref())?;
    Ok(ConfigOverrideSettingsResponse {
        config_type: KIND.as_str().to_owned(),
        values: mask_sensitive_fields(KIND, &values),
        field_schema: field_schema(KIND),
    })
}

pub(super) async fn save(
    state: &VaultState,
    mut values: Object,
    actor: &Actor,
) -> Result<Success, RouteError> {
    let database = state.database.as_ref().ok_or(RouteError::NoDatabase)?;
    let row = database.read().await?;
    let before = prior(state, row.as_ref())?;
    for field in KIND.fields() {
        if let Some(JsonValue::String(text)) = before
            .get(field.name)
            .filter(|_| !values.contains_key(field.name))
        {
            if !text.is_empty() {
                values.insert(field.name.to_owned(), JsonValue::String(text.clone()));
            }
        }
    }
    values.retain(|_, value| !matches!(value, JsonValue::String(text) if text.is_empty()));
    validate(&values)?;
    initialize(state, &values)?;
    let encrypted = encrypt_env(&values, &state.cipher, None)?;
    let encoded = serde_json::to_string(&encrypted)?;
    database
        .upsert_config_override(KIND.as_str(), &encoded)
        .await?;
    state
        .runtime
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .marker
        .vault_last_config = Some(JsonValue::Object(encrypted));
    let action = if row.is_some() {
        AuditAction::Updated
    } else {
        AuditAction::Created
    };
    audit(state, actor, action, Some(&before), Some(&values));
    Ok(Success {
        status: "success",
        message: "Hashicorp Vault configuration updated successfully".to_owned(),
    })
}

pub(super) async fn delete(state: &VaultState, actor: &Actor) -> Result<Success, RouteError> {
    let database = state.database.as_ref().ok_or(RouteError::NoDatabase)?;
    let row = database.read().await?;
    let before = match row.as_ref().filter(|value| !value.is_null()) {
        Some(stored) => decode_stored_override(stored, KIND)
            .ok()
            .map(|values| decrypt_env(&values, &state.cipher)),
        None => None,
    };
    let deleted = database.delete().await?;
    {
        let mut runtime = state.runtime.lock().unwrap_or_else(PoisonError::into_inner);
        let snapshot = runtime.environment.snapshot();
        let Runtime {
            environment,
            marker,
            control,
        } = &mut *runtime;
        let mut bridge = ControlBridge {
            control: control.as_mut(),
            environment: &snapshot,
        };
        clear_hashicorp_vault_state(environment, marker, &mut bridge);
    }
    if deleted {
        audit(state, actor, AuditAction::Deleted, before.as_ref(), None);
    }
    Ok(Success {
        status: "success",
        message: "Hashicorp Vault configuration deleted successfully".to_owned(),
    })
}

fn prior(state: &VaultState, row: Option<&JsonValue>) -> Result<Object, RouteError> {
    if let Some(stored) = row.filter(|value| !value.is_null()) {
        return Ok(decrypt_env(
            &decode_stored_override(stored, KIND)?,
            &state.cipher,
        ));
    }
    let runtime = state.runtime.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(environment_values(&runtime.environment.snapshot()))
}

fn environment_values(snapshot: &EnvironmentSnapshot) -> Object {
    KIND.fields()
        .iter()
        .map(|field| {
            let value = snapshot
                .values
                .get(field.env_var)
                .cloned()
                .map_or(JsonValue::Null, JsonValue::String);
            (field.name.to_owned(), value)
        })
        .collect()
}

fn validate(values: &Object) -> Result<(), RouteError> {
    if !values.contains_key("vault_addr") {
        return Err(RouteError::Address);
    }
    if values.contains_key("vault_token")
        || (values.contains_key("approle_role_id") && values.contains_key("approle_secret_id"))
        || (values.contains_key("client_cert") && values.contains_key("client_key"))
    {
        return Ok(());
    }
    Err(RouteError::Authentication)
}

fn initialize(state: &VaultState, values: &Object) -> Result<(), RouteError> {
    let mut runtime = state.runtime.lock().unwrap_or_else(PoisonError::into_inner);
    let previous = environment_values(&runtime.environment.snapshot());
    runtime
        .environment
        .apply(&project_environment(KIND, values));
    let snapshot = runtime.environment.snapshot();
    let mut bridge = ControlBridge {
        control: runtime.control.as_mut(),
        environment: &snapshot,
    };
    if let Err(source) = bridge.initialize(KeyManagementSystem::HashicorpVault) {
        runtime
            .environment
            .apply(&project_environment(KIND, &previous));
        return Err(RouteError::Initialize(source));
    }
    Ok(())
}

fn audit(
    state: &VaultState,
    actor: &Actor,
    action: AuditAction,
    before: Option<&Object>,
    after: Option<&Object>,
) {
    let entry = OverrideAuditEntry {
        object_id: KIND.as_str(),
        action,
        before_config: before,
        after_config: after,
        litellm_changed_by: actor.changed_by.as_deref(),
        user_id: actor.caller.user_id.as_deref(),
        admin_name: Some(LITELLM_PROXY_ADMIN_NAME),
        api_key: actor.caller.api_key.clone(),
    };
    let _submission = submit_override_audit_log(state.audit.as_ref(), entry);
}
