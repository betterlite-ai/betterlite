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
    written: WrittenUser<'_>,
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
    let updated = match effects.reread_user(written.user_id).await {
        Ok(Some(updated)) => updated,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(
                user_id = written.user_id,
                error = %error,
                "Failed to create audit log for user"
            );
            return;
        }
    };
    let Ok(after_value) = user_row_dump(&updated) else {
        tracing::warn!(
            user_id = written.user_id,
            "Failed to create audit log for user: the updated row cannot be encoded"
        );
        return;
    };
    let before_value = match existing {
        Some(row) => match user_row_dump(row) {
            Ok(text) => Some(text),
            Err(error) => {
                tracing::warn!(error = %error, "Failed to create audit log for user");
                return;
            }
        },
        None => None,
    };
    let audit = UserUpdateAudit {
        user_id: updated.user_id,
        changed_by: changed_by.map(str::to_owned),
        before_value,
        after_value,
    };
    if let Err(error) = effects.schedule_audit(audit) {
        tracing::warn!(error = %error, "Failed to create audit log for user");
    }
}
