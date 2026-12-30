use crate::password_policy::bulk::Verdict;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::identity_rows::Payload;
use betterlite_server_base::audit_events::record::timestamp_text;
use secrecy::ExposeSecret as _;
use serde::Deserialize as _;
use serde::de::value::StrDeserializer;
use serde_json::Error as JsonError;

use crate::key_patch_fields::string_of;
use crate::proxy_request_contracts::user::UpdateUserRequest;
use crate::user_contracts::bulk_update::{BulkUpdateUserResponse, UserUpdateResult};
use crate::user_update::error::UserUpdateError;
use crate::user_update::service::UpdateCaller;

use super::error::BulkError;
use super::{BulkContext, check_count};

pub(super) async fn update_users(
    users: &[UpdateUserRequest],
    context: &BulkContext<'_>,
) -> Result<BulkUpdateUserResponse, BulkError> {
    let passwords: Vec<_> = users
        .iter()
        .filter_map(|user| user.fields.password.clone())
        .collect();
    let verdicts = context.effects.preflight(&passwords).await?;
    let mut response = BulkUpdateUserResponse {
        results: Vec::new(),
        total_requested: check_count(users.len())?,
        successful_updates: 0,
        failed_updates: 0,
    };
    let caller = UpdateCaller {
        caller: context.caller.caller,
        changed_by: context.caller.changed_by,
        password_prevalidated: true,
    };
    for user in users {
        let result = update_one(user, &verdicts, &caller, context).await;
        match result {
            Ok(updated) => {
                response.successful_updates = response.successful_updates.saturating_add(1);
                response.results.push(updated);
            }
            Err(error) => {
                tracing::error!(error = ?error, "Failed to update user");
                tracing::error!(error = %error, "Failed to update user");
                response.failed_updates = response.failed_updates.saturating_add(1);
                response.results.push(failure(user, &error));
            }
        }
    }
    Ok(response)
}

fn success(request: &UpdateUserRequest, response: JsonData) -> Result<UserUpdateResult, BulkError> {
    let JsonData::Object(mut fields) = response else {
        return Err(BulkError::ResponseShape);
    };
    // The single-user write has already serialized the stored row inside data.
    if let Some(JsonData::Object(data)) = fields.get_mut("data") {
        for name in [
            "created_at",
            "updated_at",
            "budget_reset_at",
            "last_breach_check_at",
        ] {
            if let Some(JsonData::String(text)) = data.get_mut(name) {
                let time = Timestamp::deserialize(StrDeserializer::<JsonError>::new(text))?;
                *text = timestamp_text(time.utc().fixed_offset(), "Z");
            }
        }
    }
    // The pinned helper tests the response, not the result of response.get("user_id").
    let user_id = if fields.is_empty() {
        request.user_id.clone()
    } else {
        fields.get("user_id").and_then(string_of).map(str::to_owned)
    };
    Ok(UserUpdateResult {
        user_id,
        user_email: request.user_email.clone(),
        success: true,
        error: None,
        updated_user: Some(Payload(fields)),
    })
}

fn failure(request: &UpdateUserRequest, error: &BulkError) -> UserUpdateResult {
    let message = match error {
        BulkError::User(UserUpdateError::Http { status, detail }) => {
            format!("{status}: {}", detail.message())
        }
        BulkError::HttpError { status, message } => format!("{status}: {message}"),
        BulkError::Database(_)
        | BulkError::Driver(_)
        | BulkError::Forbidden(_)
        | BulkError::MissingEmail
        | BulkError::DirectJson { .. }
        | BulkError::ResponseShape
        | BulkError::User(_)
        | BulkError::Password(_)
        | BulkError::Json(_)
        | BulkError::Count(_) => error.to_string(),
    };
    UserUpdateResult {
        user_id: request.user_id.clone(),
        user_email: request.user_email.clone(),
        success: false,
        error: Some(message),
        updated_user: None,
    }
}

async fn update_one(
    user: &UpdateUserRequest,
    verdicts: &[Verdict],
    caller: &UpdateCaller<'_>,
    context: &BulkContext<'_>,
) -> Result<UserUpdateResult, BulkError> {
    if let Some(password) = &user.fields.password {
        let verdict = verdicts
            .iter()
            .find(|verdict| verdict.password.expose_secret() == password.expose_secret());
        if let Some(error) = verdict.and_then(|found| found.error.clone()) {
            return Err(BulkError::Password(error));
        }
    }
    let payload = context
        .effects
        .update_user(user, caller, &context.settings)
        .await?;
    success(user, payload)
}
