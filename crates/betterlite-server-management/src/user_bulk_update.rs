use crate::user_contracts::bulk_update::{BulkUpdateUserRequest, BulkUpdateUserResponse};
use crate::user_update::service::{UpdateCaller, UpdateSettings};

use self::effects::BulkEffects;
use self::error::BulkError;

pub mod effects;
pub mod error;
mod fast;
mod individual;
pub mod postgres;
pub mod store;
mod tests;

pub struct BulkContext<'call> {
    pub caller: UpdateCaller<'call>,
    pub settings: UpdateSettings<'call>,
    pub effects: &'call dyn BulkEffects,
}

pub async fn bulk_user_update(
    request: &BulkUpdateUserRequest,
    context: &BulkContext<'_>,
) -> Result<BulkUpdateUserResponse, BulkError> {
    if !context.effects.database_connected() {
        return Err(BulkError::HttpError {
            status: 500,
            message: String::from("Database not connected"),
        });
    }
    let role = request
        .user_updates
        .as_ref()
        .and_then(|fields| fields.user_role)
        .or_else(|| {
            request
                .users
                .as_ref()
                .and_then(|users| users.iter().find_map(|user| user.fields.user_role))
        });
    if role.is_some() && !context.caller.caller.is_proxy_admin() {
        return Err(BulkError::Forbidden(
            "Only proxy admins can modify user roles.",
        ));
    }
    if request.all_users == Some(true)
        && let Some(patch) = &request.user_updates
    {
        return fast::update_all(patch, context).await;
    }
    let users = request.users.as_deref().filter(|users| !users.is_empty())
        .ok_or_else(|| BulkError::HttpError { status: 400, message: String::from("Must specify either 'users' for individual updates or 'all_users=True' with 'user_updates' for bulk updates") })?;
    check_count(users.len())?;
    individual::update_users(users, context).await
}

fn check_count(count: usize) -> Result<i64, BulkError> {
    if count == 0 {
        return Err(BulkError::HttpError {
            status: 400,
            message: String::from("No users found to update"),
        });
    }
    if count > 500 {
        return Err(BulkError::HttpError {
            status: 400,
            message: format!("Maximum 500 users can be updated at once. Found {count} users."),
        });
    }
    i64::try_from(count).map_err(BulkError::Count)
}
