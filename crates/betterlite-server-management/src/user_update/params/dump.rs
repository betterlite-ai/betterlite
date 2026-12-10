use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::decode::{to_json, to_object};
use secrecy::ExposeSecret as _;

use crate::key_patch_fields::Row;
use crate::proxy_request_contracts::user::UpdateUserRequest;
use crate::user_update::error::UserUpdateError;

// data.model_dump(exclude_unset=True): every field the caller sent, with an explicit null kept as null.
pub(crate) fn request_dump(request: &UpdateUserRequest) -> Result<Row, UserUpdateError> {
    let mut data = to_object(&request.fields.base)?;
    dump_supplied_fields(request, &mut data)?;
    Ok(data)
}

// data.model_dump(exclude_unset=True, exclude_none=True), the projection B894's catalog loop reads.
pub(crate) fn request_projection(request: &UpdateUserRequest) -> Result<Row, UserUpdateError> {
    let mut projection = request_dump(request)?;
    projection.retain(|_field, value| !matches!(value, JsonData::Null));
    Ok(projection)
}

fn dump_supplied_fields(
    request: &UpdateUserRequest,
    data: &mut Row,
) -> Result<(), UserUpdateError> {
    let fields = &request.fields;
    let supplied = &fields.supplied;
    let password = password_json(fields.password.as_ref());
    let spend = to_json(&fields.spend)?;
    let metadata = to_json(&fields.metadata)?;
    let user_alias = to_json(&fields.user_alias)?;
    let user_role = to_json(&fields.user_role)?;
    let max_budget = to_json(&fields.max_budget)?;
    let user_id = to_json(&request.user_id)?;
    let user_email = to_json(&request.user_email)?;
    let values = [
        ("password", supplied.contains("password"), password),
        ("spend", supplied.contains("spend"), spend),
        ("metadata", supplied.contains("metadata"), metadata),
        ("user_alias", supplied.contains("user_alias"), user_alias),
        ("user_role", supplied.contains("user_role"), user_role),
        ("max_budget", supplied.contains("max_budget"), max_budget),
        ("user_id", request.user_id.is_some(), user_id),
        ("user_email", request.user_email.is_some(), user_email),
    ];
    for (field, was_supplied, value) in values {
        if was_supplied {
            data.insert(field.to_owned(), value);
        }
    }
    Ok(())
}

fn password_json(password: Option<&secrecy::SecretString>) -> JsonData {
    password.map_or(JsonData::Null, |secret| {
        JsonData::String(secret.expose_secret().to_owned())
    })
}
