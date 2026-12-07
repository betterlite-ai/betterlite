use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::model_team_assignment::types::StoredDeployment;

use super::error::CreateFailure;

// The row a successful create answers with: LiteLLM_ProxyModelTable as FastAPI renders the Prisma row.
// The two timestamps are the database's and stay null here until a read returns them.
#[must_use]
pub fn created_row(row: &StoredDeployment, actor: Option<&str>) -> JsonObject {
    let audit = actor.unwrap_or(LITELLM_PROXY_ADMIN_NAME);
    let mut body = JsonObject::new();
    body.insert("model_id".to_owned(), Json::Text(row.model_id.clone()));
    body.insert("model_name".to_owned(), Json::Text(row.model_name.clone()));
    body.insert(
        "litellm_params".to_owned(),
        Json::Object(row.litellm_params.clone()),
    );
    body.insert(
        "model_info".to_owned(),
        Json::Object(row.model_info.clone()),
    );
    body.insert("blocked".to_owned(), Json::Bool(row.blocked));
    body.insert("created_at".to_owned(), Json::Null);
    body.insert("created_by".to_owned(), Json::Text(audit.to_owned()));
    body.insert("updated_at".to_owned(), Json::Null);
    body.insert("updated_by".to_owned(), Json::Text(audit.to_owned()));
    body
}

// openai_exception_handler's body for the ProxyException add_new_model's outer catch raises.
#[must_use]
pub fn failure(failure: &CreateFailure) -> Response {
    let exception = failure.exception.as_ref();
    let status = exception
        .code
        .parse::<u16>()
        .ok()
        .and_then(|code| StatusCode::from_u16(code).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ErrorResponse {
        error: ErrorObject {
            message: exception.message.clone(),
            error_type: WireField::Text(exception.error_type.clone()),
            param: exception
                .param
                .clone()
                .map_or(WireField::Null, WireField::Text),
            code: WireField::Text(exception.code.clone()),
        },
    };
    (status, Json(body)).into_response()
}

#[must_use]
pub fn success(row: &StoredDeployment, actor: Option<&str>) -> Response {
    (StatusCode::OK, Json(created_row(row, actor))).into_response()
}
