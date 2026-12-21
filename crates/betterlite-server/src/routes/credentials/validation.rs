use std::collections::BTreeMap;

use axum::Json;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_rows::ResourceRowsError;
use betterlite_db::resource_rows::credential::CreateCredentialItem;
use betterlite_error::envelope::DetailBody;
use betterlite_server_management::model_group_budget::errors::ValidationIssue;
use betterlite_server_management::ui_settings_routes::decode::decode_ui_settings_patch;

use crate::routes::customer_validation::validation_error;

pub(super) fn invalid_body(method: &Method, bytes: &[u8]) -> Option<Response> {
    let Ok(Json(body)) = Json::<JsonData>::from_bytes(bytes) else {
        let issue = decode_ui_settings_patch(bytes).err()?.issue();
        let detail = BTreeMap::from([("detail", [issue])]);
        return Some((StatusCode::UNPROCESSABLE_ENTITY, Json(detail)).into_response());
    };
    let fields = match &body {
        JsonData::Object(fields) => fields,
        JsonData::Null => return Some(validation_error("missing", "Field required".to_owned())),
        JsonData::Array(_) | JsonData::String(_) | JsonData::Bool(_) | JsonData::Number(_) => {
            return Some(validation_error(
                "model_attributes_type",
                "Input should be a valid dictionary or object to extract fields from".to_owned(),
            ));
        }
    };
    let detail = field_issues(fields);
    if method == Method::POST
        && let Err(error @ ResourceRowsError::CredentialValueRequired) =
            CreateCredentialItem::try_from(body)
    {
        return Some(validation_error(
            "value_error",
            format!("Value error, {error}"),
        ));
    }
    if detail.is_empty() {
        return None;
    }
    Some(
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(DetailBody { detail }),
        )
            .into_response(),
    )
}

fn field_issues(fields: &BTreeMap<String, JsonData>) -> Vec<ValidationIssue> {
    let mut detail = Vec::new();
    for field in [
        "credential_name",
        "credential_info",
        "credential_values",
        "model_id",
    ] {
        let optional = matches!(field, "credential_values" | "model_id");
        let text = matches!(field, "credential_name" | "model_id");
        let (kind, msg) = match fields.get(field) {
            None | Some(JsonData::Null) if optional => continue,
            None => ("missing", "Field required"),
            Some(JsonData::String(_)) if text => continue,
            Some(JsonData::Object(_)) if !text => continue,
            Some(_) if text => ("string_type", "Input should be a valid string"),
            Some(_) => ("dict_type", "Input should be a valid dictionary"),
        };
        detail.push(ValidationIssue {
            kind,
            loc: vec!["body".to_owned(), field.to_owned()],
            msg,
        });
    }
    detail
}
