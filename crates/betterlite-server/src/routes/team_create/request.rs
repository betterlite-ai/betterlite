use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_management::team_request_contracts::create::NewTeamRequest;
use serde::Serialize;

// FastAPI's 422 body for a body the request model rejects, as the budget routes answer one.
#[derive(Serialize)]
struct ValidationBody {
    detail: String,
}

pub(super) fn decode(body: &[u8]) -> Result<NewTeamRequest, Box<Response>> {
    let value: JsonData = serde_json::from_slice(body).map_err(|error| {
        let rejection = ValidationBody {
            detail: error.to_string(),
        };
        Box::new((StatusCode::UNPROCESSABLE_ENTITY, AxumJson(rejection)).into_response())
    })?;
    NewTeamRequest::from_value(&value).map_err(|error| {
        let rejection = ValidationBody {
            detail: error.to_string(),
        };
        Box::new((StatusCode::UNPROCESSABLE_ENTITY, AxumJson(rejection)).into_response())
    })
}
