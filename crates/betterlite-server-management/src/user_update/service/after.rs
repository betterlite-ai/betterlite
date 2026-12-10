use betterlite_db::budget_permission_rows::JsonData;

use crate::key_patch_fields::string_of;
use crate::user_fields::strip::strip_password_from_response;
use crate::user_update::audit::{WrittenUser, schedule_update_audit};
use crate::user_update::entitlement::entitlement_cache_keys;
use crate::user_update::error::UserUpdateError;

use super::{AfterWrite, Written};

// The source's post-write sequence: revocation and audit warn, spend and eviction surface, cache deletes warn.
pub(super) async fn after_write(
    written: Written,
    context: &AfterWrite<'_>,
) -> Result<JsonData, UserUpdateError> {
    revoke_after_password(&written, context).await;
    schedule_written_audit(&written, context).await;
    invalidate_spend_after(&written, context).await?;
    evict_after(&written, context).await?;
    invalidate_entitlements(&written, context).await;
    Ok(strip_written_response(written))
}

async fn revoke_after_password(written: &Written, context: &AfterWrite<'_>) {
    if !context.values.contains_key("password") {
        return;
    }
    match context.effects.revoke_ui_sessions(&written.user_id).await {
        Ok(revoked) => {
            tracing::info!(
                user_id = %written.user_id,
                revoked,
                "Revoked UI sessions after an admin password change"
            );
        }
        Err(error) => {
            tracing::error!(
                user_id = %written.user_id,
                error = %error,
                "Failed to revoke UI session keys; existing sessions remain valid until they expire"
            );
        }
    }
}

async fn schedule_written_audit(written: &Written, context: &AfterWrite<'_>) {
    let changed_by = context
        .caller
        .changed_by
        .or(context.caller.caller.user_id.as_deref());
    schedule_update_audit(
        context.effects,
        context.existing,
        &WrittenUser {
            user_id: &written.user_id,
            bare_model: written.bare_model,
        },
        changed_by,
    )
    .await;
}

async fn invalidate_spend_after(
    written: &Written,
    context: &AfterWrite<'_>,
) -> Result<(), UserUpdateError> {
    if context.values.contains_key("spend") {
        context.effects.invalidate_spend(&written.user_id).await?;
    }
    Ok(())
}

async fn evict_after(written: &Written, context: &AfterWrite<'_>) -> Result<(), UserUpdateError> {
    if context.values.contains_key("max_budget")
        || context.values.contains_key("model_max_budget")
        || context.metadata_sent
    {
        context.effects.evict_user(&written.user_id).await?;
    }
    Ok(())
}

async fn invalidate_entitlements(written: &Written, context: &AfterWrite<'_>) {
    if !context.values.contains_key("object_permission_id") {
        return;
    }
    let existing_id = context
        .existing
        .and_then(|user| user.object_permission_id.as_deref());
    let incoming_id = context
        .values
        .get("object_permission_id")
        .and_then(string_of);
    for key in entitlement_cache_keys(existing_id, incoming_id, Some(&written.user_id)) {
        if let Err(error) = context.effects.delete_cache_key(&key).await {
            tracing::warn!(
                cache_key = key.as_str(),
                error = %error,
                "Failed to invalidate cached entitlement key"
            );
        }
    }
}

fn strip_written_response(written: Written) -> JsonData {
    let mut response = written.response;
    if !written.bare_model {
        strip_password_from_response(&mut response);
    }
    response
}
