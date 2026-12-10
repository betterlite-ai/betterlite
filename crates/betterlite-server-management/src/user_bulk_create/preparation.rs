use std::collections::BTreeMap;

use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::user_fields::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::decode::{decode_group, to_object};
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::key_fields::values::Amount;
use serde::Serialize;

use crate::bulk_user_write::contracts::{PendingUser, PreparedUser, RowFailure};
use crate::bulk_user_write::user_row::UserRow;
use crate::user_fields::new_user::update_new_user_params;

use super::error::CreateError;
use super::ports::Collaborators;

#[derive(Serialize)]
struct UserFields<'user> {
    user_id: &'user str,
    user_email: Option<&'user str>,
    user_alias: Option<&'user str>,
    user_role: Option<UserRole>,
    max_budget: Option<Amount>,
    auto_create_key: bool,
    sso_user_id: Option<&'user str>,
    organizations: Option<&'user [String]>,
}

fn request_fields(user: &PendingUser) -> Result<BTreeMap<String, JsonData>, DecodeError> {
    let request = &user.request.request;
    let mut fields = request.base.project()?.resolved;
    fields.extend(to_object(&UserFields {
        user_id: &user.user_id,
        user_email: request.user_email.as_deref(),
        user_alias: request.user_alias.as_deref(),
        user_role: request.user_role,
        max_budget: request.max_budget,
        auto_create_key: request.auto_create_key,
        sso_user_id: request.sso_user_id.as_deref(),
        organizations: request.organizations.as_deref(),
    })?);
    Ok(fields)
}

pub(super) async fn prepare<B>(
    backend: &B,
    pending: Vec<PendingUser>,
    settings: &Settings,
    defaults: Option<&DefaultUserParams>,
) -> (Vec<PreparedUser>, Vec<RowFailure>)
where
    B: Collaborators,
{
    let mut prepared = Vec::new();
    let mut failures = Vec::new();
    for user in pending {
        match prepare_one(backend, &user, settings, defaults).await {
            Ok(row) => prepared.push(PreparedUser { pending: user, row }),
            Err(error) => {
                tracing::warn!(
                    index = user.index,
                    error = error_kind::<B>(&error),
                    "/user/bulk_new: could not prepare row"
                );
                failures.push(RowFailure {
                    index: user.index,
                    user_id: Some(user.user_id),
                    user_email: user.request.request.user_email,
                    error: match &error {
                        CreateError::Collaborator(source) => B::failure_message(source),
                        CreateError::Decode(_)
                        | CreateError::Defaults(_)
                        | CreateError::Write(_)
                        | CreateError::Access(_)
                        | CreateError::Count(_) => error.to_string(),
                    },
                });
            }
        }
    }
    (prepared, failures)
}

async fn prepare_one<B>(
    backend: &B,
    user: &PendingUser,
    settings: &Settings,
    defaults: Option<&DefaultUserParams>,
) -> Result<UserRow, CreateError<B::Error>>
where
    B: Collaborators,
{
    let mut fields = request_fields(user)?;
    update_new_user_params(
        settings,
        defaults,
        &mut fields,
        user.request.request.user_role,
    );
    backend
        .set_permission(&mut fields)
        .await
        .map_err(CreateError::Collaborator)?;
    Ok(decode_group(&fields)?)
}

fn error_kind<B>(error: &CreateError<B::Error>) -> &str
where
    B: Collaborators,
{
    match error {
        CreateError::Collaborator(source) => B::error_kind(source),
        CreateError::Decode(_) => "ValidationError",
        CreateError::Defaults(_) => "ConfigError",
        CreateError::Write(source) => source.kind(),
        CreateError::Access(_) => "AccessError",
        CreateError::Count(_) => "OverflowError",
    }
}
