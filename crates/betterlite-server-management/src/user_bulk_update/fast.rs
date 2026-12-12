use betterlite_db::budget_permission_rows::JsonData;
use futures_util::future::join_all;

use crate::key_patch_fields::Row;
use crate::proxy_request_contracts::user::{UpdateUserFields, UpdateUserRequest};
use crate::user_contracts::bulk_update::BulkUpdateUserResponse;
use crate::user_update::effects::UserUpdateAudit;
use crate::user_update::params::{ParamsClock, prepare_params};

use super::effects::SnapshotUser;
use super::error::BulkError;
use super::individual::update_users;
use super::{BulkContext, check_count};

const INVALIDATION_BATCH_SIZE: usize = 50;

pub(super) async fn update_all(
    fields: &UpdateUserFields,
    context: &BulkContext<'_>,
) -> Result<BulkUpdateUserResponse, BulkError> {
    check_all_users(fields, context)?;
    let users = context.effects.snapshot().await?;
    let count = check_count(users.len())?;
    let patch = prepared_patch(fields, context)?;
    let mut response = BulkUpdateUserResponse {
        results: Vec::new(),
        total_requested: count,
        successful_updates: 0,
        failed_updates: 0,
    };
    let outcome = apply_patch(&users, &patch, context, &mut response).await;
    if let Err(error) = outcome {
        tracing::error!(error = ?error, "Failed to perform bulk update");
        if response.successful_updates == 0 {
            return fallback(fields, &users, context).await;
        }
    }
    Ok(response)
}

async fn apply_patch(
    users: &[SnapshotUser],
    patch: &Row,
    context: &BulkContext<'_>,
    response: &mut BulkUpdateUserResponse,
) -> Result<(), BulkError> {
    let mut database_patch = patch.clone();
    if let Some(value) = patch.get("model_max_budget") {
        database_patch.insert(
            "model_max_budget".to_owned(),
            JsonData::String(serde_json::to_string(value)?),
        );
    }
    context.effects.write_all(&database_patch).await?;
    if patch.contains_key("max_budget") || patch.contains_key("model_max_budget") {
        for chunk in users.chunks(INVALIDATION_BATCH_SIZE) {
            let outcomes = join_all(
                chunk
                    .iter()
                    .map(|user| context.effects.evict_user(&user.user_id)),
            )
            .await;
            for outcome in outcomes {
                outcome?;
            }
        }
    }
    for user in users {
        response.results.push(context.effects.result(user, patch)?);
        response.successful_updates = response.successful_updates.saturating_add(1);
    }
    if let Err(error) = audit(context, patch, users.len()) {
        tracing::warn!(error = %error, "Failed to create bulk audit log");
    }
    Ok(())
}

fn audit(context: &BulkContext<'_>, patch: &Row, count: usize) -> Result<(), BulkError> {
    if matches!(patch.get("budget_reset_at"), Some(JsonData::String(_))) {
        tracing::warn!("Failed to create bulk audit log: datetime is not JSON serializable");
        return Ok(());
    }
    context.effects.schedule_audit(UserUpdateAudit {
        user_id: context.caller.caller.user_id.clone().unwrap_or_default(),
        changed_by: context
            .caller
            .changed_by
            .or(context.caller.caller.user_id.as_deref())
            .map(str::to_owned),
        before_value: Some(format!("Updated {count} users")),
        after_value: serde_json::to_string(patch)?,
    })
}

fn check_all_users(fields: &UpdateUserFields, context: &BulkContext<'_>) -> Result<(), BulkError> {
    if !context.caller.caller.is_proxy_admin() {
        return Err(BulkError::Forbidden(
            "Only proxy admins can update all users at once.",
        ));
    }
    if fields.password.is_some() {
        return Err(BulkError::HttpError {
            status: 400,
            message: String::from(
                "Setting one password for all users is not supported. Use per-user updates via the 'users' list instead.",
            ),
        });
    }
    Ok(())
}

fn prepared_patch(fields: &UpdateUserFields, context: &BulkContext<'_>) -> Result<Row, BulkError> {
    let clock = ParamsClock {
        now: context.settings.now,
        reset: context.settings.budget_reset,
        database: context.settings.database,
    };
    let request = UpdateUserRequest {
        fields: fields.clone(),
        user_id: None,
        user_email: None,
    };
    let mut patch = prepare_params(&request, context.settings.config, &clock)?;
    patch.remove("user_id");
    patch.remove("user_email");
    Ok(patch)
}

async fn fallback(
    fields: &UpdateUserFields,
    users: &[SnapshotUser],
    context: &BulkContext<'_>,
) -> Result<BulkUpdateUserResponse, BulkError> {
    // The fallback copies lack user_email: the first result and its failure record both raise after the write.
    if let Some(first) = users.first() {
        let request = UpdateUserRequest {
            fields: fields.clone(),
            user_id: Some(first.user_id.clone()),
            user_email: None,
        };
        update_users(&[request], context).await?;
    }
    tracing::error!("Failed to construct fallback result: user_email is absent");
    Err(BulkError::MissingEmail)
}
