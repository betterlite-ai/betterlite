use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::{AuditEventSink, ObjectAuditLog};
use serde::ser::Error as _;

use super::error::TeamKeyAuditError;
use crate::key_events::audit::KeyEventAudit;
use crate::key_events::deleted::create_key_deleted_audit_logs;
use crate::key_events::types::KeyEventCaller;

// the relations Prisma's exclude_none recurses into; every other column is plain JSON and keeps its nulls
const NESTED_MODELS: [&str; 2] = ["litellm_model_table", "object_permission"];

pub struct TeamAuditEntry<'entry> {
    pub object_id: &'entry str,
    pub before_value: &'entry str,
    pub litellm_changed_by: Option<&'entry str>,
    pub caller: &'entry CallerIdentity,
    pub litellm_proxy_admin_name: Option<&'entry str>,
}

pub trait TeamDeleteAudit: Send + Sync {
    fn is_enabled(&self) -> bool;
    fn schedule_team_deleted(&self, entry: &TeamAuditEntry<'_>);
    fn schedule_key_deleted(
        &self,
        keys: &[LiteLLMVerificationToken],
        caller: &KeyEventCaller,
        litellm_changed_by: Option<&str>,
    ) -> Result<(), TeamKeyAuditError>;
}

pub struct SinkTeamDeleteAudit {
    pub sink: Arc<AuditEventSink>,
    pub spawner: Arc<dyn AuditTaskSpawner>,
    pub key_audit: KeyEventAudit,
}

impl TeamDeleteAudit for SinkTeamDeleteAudit {
    fn is_enabled(&self) -> bool {
        self.sink.settings.is_audit_logging_enabled(None)
    }

    fn schedule_team_deleted(&self, entry: &TeamAuditEntry<'_>) {
        let sink = Arc::clone(&self.sink);
        let object_id = entry.object_id.to_owned();
        let before_value = entry.before_value.to_owned();
        let caller = entry.caller.clone();
        let header = entry.litellm_changed_by.map(str::to_owned);
        let admin_name = entry.litellm_proxy_admin_name.map(str::to_owned);
        let task: AuditCallbackFuture = Box::pin(async move {
            sink.create_object_audit_log(ObjectAuditLog {
                object_id: &object_id,
                action: AuditAction::Deleted,
                litellm_changed_by: header.as_deref(),
                caller: &caller,
                litellm_proxy_admin_name: admin_name.as_deref(),
                table_name: AuditTable::Team,
                before_value: Some(&before_value),
                after_value: Some("{}"),
            })
            .await;
        });
        self.spawner.spawn(task);
    }

    fn schedule_key_deleted(
        &self,
        keys: &[LiteLLMVerificationToken],
        caller: &KeyEventCaller,
        litellm_changed_by: Option<&str>,
    ) -> Result<(), TeamKeyAuditError> {
        create_key_deleted_audit_logs(
            &self.key_audit,
            keys.iter()
                .cloned()
                .map(Ok::<LiteLLMVerificationToken, serde_json::Error>),
            caller,
            litellm_changed_by,
        )
        .map_err(TeamKeyAuditError::from)
    }
}

// team_row.json(exclude_none=True), as the re-read row Prisma hands get_data
pub fn team_audit_value(team: &LiteLLMTeamTable) -> Result<String, serde_json::Error> {
    let mut value = serde_json::to_value(team)?;
    let JsonValue::Object(fields) = &mut value else {
        return Err(serde_json::Error::custom("a team row is not a JSON object"));
    };
    fields.retain(|_, field| !field.is_null());
    for name in NESTED_MODELS {
        if let Some(JsonValue::Object(nested)) = fields.get_mut(name) {
            nested.retain(|_, field| !field.is_null());
        }
    }
    serde_json::to_string(&value)
}
