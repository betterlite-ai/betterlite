use betterlite_db::identity_rows::user::LiteLLMUserTable;

use crate::user_bulk_delete::audit::user_row_dump;
use crate::user_update::effects::{UserUpdateAudit, UserUpdateEffects};

// The row a successful write returned, and whether it came back as a bare model.
pub struct WrittenUser<'written> {
    pub user_id: &'written str,
    pub bare_model: bool,
}

// _schedule_user_update_audit_log: reread the row and hand the sink a future; every failure warns.
pub async fn schedule_update_audit(
    effects: &dyn UserUpdateEffects,
    existing: Option<&LiteLLMUserTable>,
    written: &WrittenUser<'_>,
    changed_by: Option<&str>,
) {
    if written.bare_model {
        // LiteLLM indexes the bare insert model and raises; betterlite names the same failure and continues.
        tracing::warn!(
            user_id = written.user_id,
            "Failed to create audit log for user: the insert response is a bare model"
        );
        return;
    }
    let Some(updated) = reread_for_audit(effects, written.user_id).await else {
        return;
    };
    let Some(after_value) = dump_for_audit(&updated, written.user_id) else {
        return;
    };
    let Some(before_value) = before_for_audit(existing) else {
        return;
    };
    submit_update_audit(
        effects,
        updated.user_id,
        changed_by,
        before_value,
        after_value,
    );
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
    match user_row_dump(updated) {
        Ok(text) => Some(text),
        Err(_) => {
            tracing::warn!(
                user_id,
                "Failed to create audit log for user: the updated row cannot be encoded"
            );
            None
        }
    }
}

// None stops the audit (an unencodable row); Some(None) means there was no earlier row.
fn before_for_audit(existing: Option<&LiteLLMUserTable>) -> Option<Option<String>> {
    match existing {
        Some(row) => match user_row_dump(row) {
            Ok(text) => Some(Some(text)),
            Err(error) => {
                tracing::warn!(error = %error, "Failed to create audit log for user");
                None
            }
        },
        None => Some(None),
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
