use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::ObjectAuditLog;

use crate::audit::service::AuditService;
use crate::team_delete::audit::team_audit_value;

#[derive(Debug, thiserror::Error)]
pub enum TeamUpdateAuditError {
    #[error("the team update audit values could not be encoded")]
    Encode(#[from] serde_json::Error),
}

// existing_team_row.json(exclude_none=True) is a JSON string, then json.dumps wraps it again: the before image is deliberately encoded twice
pub fn team_update_before_value(team: &LiteLLMTeamTable) -> Result<String, serde_json::Error> {
    team_audit_value(team)
        .and_then(|projected| serde_json::to_string(&JsonValue::String(projected)))
}

pub struct TeamUpdateAudit<'entry> {
    pub existing_team_row: &'entry LiteLLMTeamTable,
    pub updated_kv: &'entry JsonValue,
    pub team_id: &'entry str,
    pub litellm_changed_by: Option<&'entry str>,
    pub caller: &'entry CallerIdentity,
    pub litellm_proxy_admin_name: Option<&'entry str>,
}

// _create_team_update_audit_log: both values are encoded before the task exists, then the write runs on the spawner
pub fn create_team_update_audit_log(
    service: &Arc<AuditService>,
    spawner: &Arc<dyn AuditTaskSpawner>,
    entry: &TeamUpdateAudit<'_>,
) -> Result<(), TeamUpdateAuditError> {
    let before_value = team_update_before_value(entry.existing_team_row)?;
    let after_value = serde_json::to_string(entry.updated_kv)?;
    let shared_service = Arc::clone(service);
    let caller = entry.caller.clone();
    let team_id = entry.team_id.to_owned();
    let header = entry.litellm_changed_by.map(str::to_owned);
    let admin_name = entry.litellm_proxy_admin_name.map(str::to_owned);
    let task: AuditCallbackFuture = Box::pin(async move {
        shared_service
            .create_object_audit_log(ObjectAuditLog {
                object_id: &team_id,
                action: AuditAction::Updated,
                litellm_changed_by: header.as_deref(),
                caller: &caller,
                litellm_proxy_admin_name: admin_name.as_deref(),
                table_name: AuditTable::Team,
                before_value: Some(&before_value),
                after_value: Some(&after_value),
            })
            .await;
    });
    spawner.spawn(task);
    Ok(())
}
