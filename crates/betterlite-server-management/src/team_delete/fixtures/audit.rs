use std::sync::{Arc, Mutex};

use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::audit_events::identity::get_audit_log_changed_by;
use secrecy::ExposeSecret as _;
use serde::ser::Error as _;

use super::world::{AuditRecord, Stage, World, lock};
use crate::bulk_team_removal::removal::writes::key_tokens;
use crate::key_events::types::KeyEventCaller;
use crate::team_delete::audit::{TeamAuditEntry, TeamDeleteAudit};
use crate::team_delete::error::TeamKeyAuditError;

pub struct FakeAudit {
    pub state: Arc<Mutex<World>>,
}

impl TeamDeleteAudit for FakeAudit {
    fn is_enabled(&self) -> bool {
        lock(&self.state).audit_enabled
    }

    fn schedule_team_deleted(&self, entry: &TeamAuditEntry<'_>) {
        let caller = entry.caller;
        let changed_by = get_audit_log_changed_by(
            entry.litellm_changed_by,
            caller,
            entry.litellm_proxy_admin_name,
        );
        let changed_by_api_key = caller
            .api_key
            .as_ref()
            .map(|api_key| api_key.expose_secret().to_owned());
        let mut state = lock(&self.state);
        state.audits.push(AuditRecord {
            object_id: entry.object_id.to_owned(),
            changed_by,
            changed_by_api_key,
            before_value: entry.before_value.to_owned(),
            updated_values: String::from("{}"),
        });
    }

    fn schedule_key_deleted(
        &self,
        keys: &[LiteLLMVerificationToken],
        _caller: &KeyEventCaller,
        _litellm_changed_by: Option<&str>,
    ) -> Result<(), TeamKeyAuditError> {
        // create_key_deleted_audit_logs returns before it builds a task while audit logging is off
        if !lock(&self.state).audit_enabled {
            return Ok(());
        }
        let mut state = lock(&self.state);
        if state.fail_at == Some(Stage::KeyAudit) {
            return Err(TeamKeyAuditError::Row(serde_json::Error::custom(
                "the key row cannot be encoded",
            )));
        }
        state.key_audits.extend(key_tokens(keys));
        drop(state);
        Ok(())
    }
}
