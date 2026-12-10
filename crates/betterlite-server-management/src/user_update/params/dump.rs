use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::decode::{to_json, to_object};
use secrecy::ExposeSecret as _;

use crate::key_patch_fields::Row;
use crate::proxy_request_contracts::user::UpdateUserRequest;
use crate::user_update::error::UserUpdateError;

// data.model_dump(exclude_unset=True): every field the caller sent, with an explicit null kept as null.
pub(crate) fn request_dump(request: &UpdateUserRequest) -> Result<Row, UserUpdateError> {
    let fields = &request.fields;
    let mut data = to_object(&fields.base)?;
    dump_extra(
        &mut data,
        fields.supplied.contains("password"),
        "password",
        &password_json(fields.password.as_ref()),
    );
    dump_extra(
        &mut data,
        fields.supplied.contains("spend"),
        "spend",
        &to_json(&fields.spend)?,
    );
    dump_extra(
        &mut data,
        fields.supplied.contains("metadata"),
        "metadata",
        &to_json(&fields.metadata)?,
    );
    dump_extra(
        &mut data,
        fields.supplied.contains("user_alias"),
        "user_alias",
        &to_json(&fields.user_alias)?,
    );
    dump_extra(
        &mut data,
        fields.supplied.contains("user_role"),
        "user_role",
        &to_json(&fields.user_role)?,
    );
    dump_extra(
        &mut data,
        fields.supplied.contains("max_budget"),
        "max_budget",
        &to_json(&fields.max_budget)?,
    );
    dump_extra(
        &mut data,
        request.user_id.is_some(),
        "user_id",
        &to_json(&request.user_id)?,
    );
    dump_extra(
        &mut data,
        request.user_email.is_some(),
        "user_email",
        &to_json(&request.user_email)?,
    );
    Ok(data)
}

// data.model_dump(exclude_unset=True, exclude_none=True), the projection B894's catalog loop reads.
pub(crate) fn request_projection(request: &UpdateUserRequest) -> Result<Row, UserUpdateError> {
    let mut projection = request_dump(request)?;
    projection.retain(|_field, value| !matches!(value, JsonData::Null));
    Ok(projection)
}

fn dump_extra(data: &mut Row, supplied: bool, field: &str, value: &JsonData) {
    if supplied {
        data.insert(field.to_owned(), value.clone());
    }
}

fn password_json(password: Option<&secrecy::SecretString>) -> JsonData {
    password.map_or(JsonData::Null, |secret| {
        JsonData::String(secret.expose_secret().to_owned())
    })
}
