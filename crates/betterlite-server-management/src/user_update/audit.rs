use betterlite_db::identity_rows::user::LiteLLMUserTable;

use crate::user_bulk_delete::audit::user_row_dump;
use crate::user_update::effects::{UserUpdateAudit, UserUpdateEffects};
use crate::user_update::error::UserUpdateError;

// The row a successful write returned, and whether it came back as a bare model.
pub struct WrittenUser<'written> {
    pub user_id: &'written str,
    pub bare_model: bool,
}

// before_for_audit's three outcomes: stop (the old row cannot be encoded), no old row, or its dump.
enum BeforeAudit {
    Stop,
    Missing,
    Value(String),
}

// _schedule_user_update_audit_log: reread the row and hand the sink a future.
pub async fn schedule_update_audit(
    effects: &dyn UserUpdateEffects,
    existing: Option<&LiteLLMUserTable>,
    written: &WrittenUser<'_>,
    changed_by: Option<&str>,
) -> Result<(), UserUpdateError> {
    if written.bare_model {
        // LiteLLM's warning subscripts the bare insert row and raises, so the route answers 400.
        return Err(UserUpdateError::Plain(String::from(
            "the inserted row cannot be audited",
        )));
    }
    let Some(updated) = reread_for_audit(effects, written.user_id).await else {
        return Ok(());
    };
    let Some(after_value) = dump_for_audit(&updated, written.user_id) else {
        return Ok(());
    };
    let before_value = match before_for_audit(existing) {
        BeforeAudit::Stop => return Ok(()),
        BeforeAudit::Missing => None,
        BeforeAudit::Value(dump) => Some(dump),
    };
    submit_update_audit(
        effects,
        updated.user_id,
        changed_by,
        before_value,
        after_value,
    );
    Ok(())
}

// A missing row skips the audit silently; a failed read warns and skips it.
async fn reread_for_audit(
    effects: &dyn UserUpdateEffects,
    user_id: &str,
) -> Option<LiteLLMUserTable> {
    match effects.reread_user(user_id).await {
        Ok(Some(updated)) => Some(updated),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(user_id, error = %error, "Failed to create audit log for user");
            None
        }
    }
}

fn dump_for_audit(updated: &LiteLLMUserTable, user_id: &str) -> Option<String> {
    user_row_dump(updated).map_or_else(
        |_error| {
            tracing::warn!(
                user_id,
                "Failed to create audit log for user: the updated row cannot be encoded"
            );
            None
        },
        Some,
    )
}

fn before_for_audit(existing: Option<&LiteLLMUserTable>) -> BeforeAudit {
    let Some(row) = existing else {
        return BeforeAudit::Missing;
    };
    match user_row_dump(row) {
        Ok(text) => BeforeAudit::Value(text),
        Err(error) => {
            tracing::warn!(error = %error, "Failed to create audit log for user");
            BeforeAudit::Stop
        }
    }
}

fn submit_update_audit(
    effects: &dyn UserUpdateEffects,
    user_id: String,
    changed_by: Option<&str>,
    before_value: Option<String>,
    after_value: String,
) {
    let audit = UserUpdateAudit {
        user_id,
        changed_by: changed_by.map(str::to_owned),
        before_value,
        after_value,
    };
    if let Err(error) = effects.schedule_audit(audit) {
        tracing::warn!(error = %error, "Failed to create audit log for user");
    }
}
