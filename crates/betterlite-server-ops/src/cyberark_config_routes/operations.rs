use super::{error::RouteError, probe::whoami_request, state::CyberArkState};
use crate::settings_api::{
    audit_header::changed_by_header, override_environment::snapshot_mapping,
};
use axum::http::HeaderMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_openai::openai_base_config::Object;
use betterlite_server_base::{
    audit_events::{enums::AuditAction, identity::CallerIdentity},
    auth_context::AuthContext,
};
use betterlite_server_management::{
    config_override_support::{
        audit::{OverrideAuditEntry, submit_override_audit_log},
        decode::decode_stored_override,
        masking::mask_sensitive_fields,
        models::{ConfigOverrideSettingsResponse, OverrideKind, field_schema},
        persist::persist_cyberark_config,
    },
    env_value_codec::decrypt_env,
    sso_settings_routes::state::audit_caller_identity,
};
use serde::Serialize;
use std::sync::PoisonError;

#[derive(Serialize)]
pub(super) struct Success {
    pub(super) status: &'static str,
    pub(super) message: String,
}
pub(super) struct Actor {
    pub identity: CallerIdentity,
    pub changed_by: Option<String>,
}
impl Actor {
    pub(super) fn new(context: &AuthContext, headers: &HeaderMap) -> Self {
        Self {
            identity: audit_caller_identity(Some(&context.principal)),
            changed_by: changed_by_header(headers),
        }
    }
}
impl CyberArkState {
    pub(super) async fn read(&self) -> Result<ConfigOverrideSettingsResponse, RouteError> {
        let row = self
            .database
            .as_ref()
            .ok_or(RouteError::NoDatabase)?
            .fetch()
            .await?;
        let values = self.prior(row.as_ref())?;
        Ok(ConfigOverrideSettingsResponse {
            config_type: "cyberark".to_owned(),
            values: mask_sensitive_fields(OverrideKind::CyberArk, &values),
            field_schema: field_schema(OverrideKind::CyberArk),
        })
    }
    pub(super) async fn save(
        &self,
        mut values: Object,
        actor: &Actor,
    ) -> Result<Success, RouteError> {
        let database = self.database.as_ref().ok_or(RouteError::NoDatabase)?;
        let row = database.fetch().await?;
        let before = self.prior(row.as_ref())?;
        merge(&mut values, &before)?;
        let previous = self
            .runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .apply(&values)?;
        let persisted = persist_cyberark_config(database.as_ref(), &self.cipher, &values).await;
        {
            let mut runtime = self.runtime.lock().unwrap_or_else(PoisonError::into_inner);
            match persisted {
                Ok(encrypted) => {
                    runtime.marker.cyberark_last_config = Some(JsonValue::Object(encrypted));
                }
                Err(source) => {
                    runtime.restore(Some(&previous));
                    drop(runtime);
                    return Err(RouteError::Persist(source));
                }
            }
        }
        let action = if row.is_some() {
            AuditAction::Updated
        } else {
            AuditAction::Created
        };
        self.audit_change(actor, action, Some(&before), Some(&values));
        Ok(Success {
            status: "success",
            message: "CyberArk configuration updated successfully".to_owned(),
        })
    }
    pub(super) async fn delete(&self, actor: &Actor) -> Result<Success, RouteError> {
        let database = self.database.as_ref().ok_or(RouteError::NoDatabase)?;
        let row = database.fetch().await?;
        let before = row
            .as_ref()
            .filter(|value| !value.is_null())
            .and_then(|value| self.prior(Some(value)).ok());
        let deleted = database.remove().await?;
        self.runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .restore(None);
        if deleted {
            self.audit_change(actor, AuditAction::Deleted, before.as_ref(), None);
        }
        Ok(Success {
            status: "success",
            message: "CyberArk configuration deleted successfully".to_owned(),
        })
    }
    pub(super) async fn probe(&self) -> Result<Success, RouteError> {
        let client = self
            .runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .control
            .cyberark_client()
            .ok_or(RouteError::NotCyberArk)?;
        let authorization = client.authorization().await.map_err(RouteError::Login)?;
        let settings = client.settings();
        let reply = self
            .exchange
            .send(whoami_request(settings, authorization))
            .await
            .map_err(RouteError::Probe)?;
        if !(200..300).contains(&reply.status) {
            return Err(RouteError::ProbeStatus);
        }
        Ok(Success {
            status: "success",
            message: format!(
                "Successfully connected to CyberArk Conjur at {}",
                settings.api_base
            ),
        })
    }
    fn prior(&self, stored: Option<&JsonValue>) -> Result<Object, RouteError> {
        match stored {
            Some(value) if !value.is_null() => {
                let decoded = decode_stored_override(value, OverrideKind::CyberArk)?;
                Ok(decrypt_env(&decoded, &self.cipher))
            }
            Some(_) | None => {
                let runtime = self.runtime.lock().unwrap_or_else(PoisonError::into_inner);
                Ok(snapshot_mapping(
                    OverrideKind::CyberArk,
                    &runtime.environment.snapshot(),
                ))
            }
        }
    }
    fn audit_change(
        &self,
        actor: &Actor,
        action: AuditAction,
        before: Option<&Object>,
        after: Option<&Object>,
    ) {
        let _submission = submit_override_audit_log(
            self.audit.as_ref(),
            OverrideAuditEntry {
                object_id: "cyberark",
                action,
                before_config: before,
                after_config: after,
                litellm_changed_by: actor.changed_by.as_deref(),
                user_id: actor.identity.user_id.as_deref(),
                admin_name: Some(LITELLM_PROXY_ADMIN_NAME),
                api_key: actor.identity.api_key.clone(),
            },
        );
    }
}
fn merge(values: &mut Object, before: &Object) -> Result<(), RouteError> {
    for field in OverrideKind::CyberArk.fields() {
        if let Some(JsonValue::String(text)) = before.get(field.name)
            && !text.is_empty()
        {
            values
                .entry(field.name.to_owned())
                .or_insert_with(|| JsonValue::String(text.clone()));
        }
    }
    values.retain(|_, value| !matches!(value, JsonValue::String(text) if text.is_empty()));
    if !values.contains_key("cyberark_api_base") {
        return Err(RouteError::Address);
    }
    if values.contains_key("cyberark_api_key")
        || (values.contains_key("client_cert") && values.contains_key("client_key"))
    {
        Ok(())
    } else {
        Err(RouteError::Credentials)
    }
}
